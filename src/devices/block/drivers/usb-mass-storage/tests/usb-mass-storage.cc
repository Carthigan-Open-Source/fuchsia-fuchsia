// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "../usb-mass-storage.h"

#include <fidl/fuchsia.hardware.block.volume/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fit/function.h>
#include <lib/fzl/vmo-mapper.h>
#include <lib/zx/vmar.h>
#include <lib/zx/vmo.h>

#include <algorithm>
#include <map>
#include <optional>
#include <span>
#include <thread>
#include <utility>
#include <vector>

#include <fbl/array.h>
#include <fbl/intrusive_double_list.h>
#include <gtest/gtest.h>
#include <usb/descriptors.h>

#include "src/lib/testing/predicates/status.h"
#include "src/storage/lib/block_client/cpp/remote_block_device.h"

namespace {
namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace frequest = fuchsia_hardware_usb_request;
namespace fusb = fuchsia_hardware_usb;

constexpr uint8_t kBlockSize = 5;
constexpr uint8_t kBulkInAddr =
    static_cast<uint8_t>(fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn) | 1u);
constexpr uint8_t kBulkOutAddr =
    static_cast<uint8_t>(fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut) | 2u);

// Mock device based on code from ums-function.c

struct __attribute__((packed)) UmsDescriptors {
  usb_interface_info_descriptor_t interface;
  usb_endpoint_info_descriptor_t bulk_in;
  usb_endpoint_info_descriptor_t bulk_out;
};

constexpr UmsDescriptors kDescriptors = {
    .interface = {
        .b_length = sizeof(usb_interface_info_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 7,
        .b_interface_protocol = 0x50,
        .i_interface = 0,
    },
    .bulk_in = {
        .b_length = sizeof(usb_endpoint_info_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = kBulkInAddr,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 64,
        .b_interval = 0,
    },
    .bulk_out = {
        .b_length = sizeof(usb_endpoint_info_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = kBulkOutAddr,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 64,
        .b_interval = 0,
    },
};

constexpr UmsDescriptors kDescriptorsInterface1 = {
    .interface = {
        .b_length = sizeof(usb_interface_info_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 1,
        .b_alternate_setting = 0,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 7,
        .b_interface_protocol = 0x50,
        .i_interface = 0,
    },
    .bulk_in = {
        .b_length = sizeof(usb_endpoint_info_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = kBulkInAddr,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 64,
        .b_interval = 0,
    },
    .bulk_out = {
        .b_length = sizeof(usb_endpoint_info_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = kBulkOutAddr,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 64,
        .b_interval = 0,
    },
};

struct Packet;
struct Packet : fbl::DoublyLinkedListable<fbl::RefPtr<Packet>>, fbl::RefCounted<Packet> {
  explicit Packet(fbl::Array<unsigned char>&& source) { data = std::move(source); }
  explicit Packet() { stall = true; }
  bool stall = false;
  fbl::Array<unsigned char> data;
};

class FakeTimer : public ums::WaiterInterface {
 public:
  zx_status_t Wait(sync_completion_t* completion, zx_duration_t duration) override {
    if (duration != ZX_TIME_INFINITE) {
      entering_timed_wait_.Signal();
    }
    zx_status_t status = timeout_handler_(completion, duration);
    if (duration == ZX_TIME_INFINITE) {
      fit::function<void()> hook;
      {
        std::scoped_lock lock(hook_lock_);
        hook = std::move(after_infinite_wait_);
      }
      if (hook) {
        hook();
      }
    }
    if (duration != ZX_TIME_INFINITE && simulate_timeout_.exchange(false)) {
      return ZX_ERR_TIMED_OUT;
    }
    return status;
  }

  void set_timeout_handler(fit::function<zx_status_t(sync_completion_t*, zx_duration_t)> handler) {
    timeout_handler_ = std::move(handler);
  }

  void set_after_infinite_wait(fit::function<void()> hook) {
    std::scoped_lock lock(hook_lock_);
    after_infinite_wait_ = std::move(hook);
  }

  void WaitUntilParked() {
    entering_timed_wait_.Wait();
    entering_timed_wait_.Reset();
  }

  void set_simulate_timeout(bool simulate_timeout) { simulate_timeout_.store(simulate_timeout); }

 private:
  fit::function<zx_status_t(sync_completion_t*, zx_duration_t)> timeout_handler_;
  std::mutex hook_lock_;
  fit::function<void()> after_infinite_wait_ TA_GUARDED(hook_lock_);
  libsync::Completion entering_timed_wait_;
  std::atomic<bool> simulate_timeout_ = false;
};

enum ErrorInjection {
  NoFault,
  RejectCacheCbw,
  RejectCacheDataStage,
};

constexpr auto kInitialTagValue = 8;

struct TransferResult {
  zx_status_t status = ZX_OK;
  size_t actual = 0;
};

struct Context {
  fbl::DoublyLinkedList<fbl::RefPtr<Packet>> pending_packets;
  size_t pending_in_offset = 0;
  ums_csw_t csw;
  const void* descs = nullptr;
  size_t desc_length = 0;
  zx_status_t get_descriptors_status = ZX_OK;
  zx_status_t get_max_lun_status = ZX_OK;
  std::optional<std::vector<uint8_t>> get_max_lun_read_data;
  std::optional<zx_status_t> reset_endpoint_status;
  std::optional<zx_status_t> get_max_transfer_size_status;
  uint8_t last_reset_endpoint_addr = 0xff;
  std::optional<uint16_t> last_reset_device_index;
  std::vector<uint8_t> cleared_endpoints;
  std::vector<uint8_t> reset_endpoints;
  uint64_t transfer_offset;
  uint64_t transfer_blocks;
  scsi::Opcode transfer_type;
  uint8_t transfer_lun;
  size_t pending_write;
  size_t pending_write_offset = 0;
  ErrorInjection failure_mode = NoFault;
  fbl::RefPtr<Packet> last_transfer;
  uint32_t tag = kInitialTagValue;
  fit::function<void()> on_request_queue;
  fit::function<void(const ums_cbw_t&)> on_cbw;
  std::optional<uint8_t> tur_csw_status;
  uint16_t last_get_max_lun_index = 0;
  uint32_t stall_next_csw_count = 0;
  std::optional<size_t> truncate_next_csw_size;
  std::optional<size_t> max_next_bulk_in_len;
  uint32_t reset_endpoint_count = 0;
  uint32_t clear_halt_count = 0;
  uint32_t reset_device_count = 0;

  TransferResult HandleBulkIn(size_t max_len,
                              fit::inline_function<void(const void*, size_t)> write_data) {
    if (on_request_queue) {
      on_request_queue();
    }
    if (pending_packets.is_empty()) {
      return {.status = ZX_OK, .actual = 0};
    }
    Packet& packet = pending_packets.front();
    if (packet.stall) {
      pending_packets.pop_front();
      pending_in_offset = 0;
      return {.status = ZX_ERR_IO_REFUSED, .actual = 0};
    }
    const size_t remaining = packet.data.size() - pending_in_offset;
    size_t len = std::min(max_len, remaining);
    if (max_next_bulk_in_len.has_value()) {
      len = std::min(len, *max_next_bulk_in_len);
      max_next_bulk_in_len.reset();
    }
    write_data(packet.data.data() + pending_in_offset, len);
    pending_in_offset += len;
    if (pending_in_offset == packet.data.size()) {
      pending_packets.pop_front();
      pending_in_offset = 0;
    }
    return {.status = ZX_OK, .actual = len};
  }

  TransferResult HandleBulkOut(std::span<const uint8_t> in_data) {
    if (on_request_queue) {
      on_request_queue();
    }
    if (pending_write) {
      const size_t to_copy = std::min(in_data.size(), pending_write);
      memcpy(last_transfer->data.data() + pending_write_offset, in_data.data(), to_copy);
      pending_write_offset += to_copy;
      pending_write -= to_copy;
      if (pending_write == 0) {
        pending_write_offset = 0;
      }
      return {.status = ZX_OK, .actual = to_copy};
    }
    if (in_data.size() < sizeof(uint32_t)) {
      csw.bmCSWStatus = CSW_FAILED;
      return {.status = ZX_ERR_IO, .actual = 0};
    }
    uint32_t header;
    memcpy(&header, in_data.data(), sizeof(header));
    header = le32toh(header);
    switch (header) {
      case CBW_SIGNATURE: {
        if (in_data.size() < sizeof(ums_cbw_t)) {
          csw.bmCSWStatus = CSW_FAILED;
          return {.status = ZX_ERR_IO, .actual = 0};
        }
        ums_cbw_t cbw;
        memcpy(&cbw, in_data.data(), sizeof(cbw));
        if (on_cbw) {
          on_cbw(cbw);
        }
        if (cbw.bCBWLUN > 3) {
          return {.status = ZX_OK, .actual = in_data.size()};
        }
        const size_t cbw_transfer_len = le32toh(cbw.dCBWDataTransferLength);
        auto enqueue_reply = [&](fbl::Array<unsigned char> reply) {
          const size_t len = std::min(reply.size(), cbw_transfer_len);
          if (len < reply.size()) {
            fbl::Array<unsigned char> truncated(new unsigned char[len], len);
            memcpy(truncated.data(), reply.data(), len);
            pending_packets.push_back(fbl::MakeRefCounted<Packet>(std::move(truncated)));
          } else {
            pending_packets.push_back(fbl::MakeRefCounted<Packet>(std::move(reply)));
          }
        };
        auto enqueue_csw = [&](uint8_t status) {
          if (stall_next_csw_count > 0) {
            const uint32_t stalls = stall_next_csw_count;
            stall_next_csw_count = 0;
            for (uint32_t i = 0; i < stalls; ++i) {
              pending_packets.push_back(fbl::MakeRefCounted<Packet>());
            }
            if (stalls >= 2) {
              return;
            }
          }
          size_t csw_len = sizeof(ums_csw_t);
          if (truncate_next_csw_size.has_value()) {
            csw_len = std::min(*truncate_next_csw_size, sizeof(ums_csw_t));
            truncate_next_csw_size.reset();
          }
          fbl::Array<unsigned char> csw_buf(new unsigned char[csw_len], csw_len);
          csw.dCSWDataResidue = 0;
          csw.dCSWTag = tag++;
          csw.bmCSWStatus = status;
          memcpy(csw_buf.data(), &csw, csw_len);
          pending_packets.push_back(fbl::MakeRefCounted<Packet>(std::move(csw_buf)));
        };
        auto data_transfer = [&] {
          if ((transfer_offset == cbw.bCBWLUN) &&
              (transfer_blocks == (cbw.bCBWLUN + 1ULL) * 65534ULL)) {
            auto opcode = static_cast<scsi::Opcode>(cbw.CBWCB[0]);
            size_t transfer_length = transfer_blocks * kBlockSize;
            fbl::Array<unsigned char> transfer(new unsigned char[transfer_length](),
                                               transfer_length);
            last_transfer = fbl::MakeRefCounted<Packet>(std::move(transfer));
            transfer_lun = cbw.bCBWLUN;
            if ((opcode == scsi::Opcode::READ_10) || (opcode == scsi::Opcode::READ_12) ||
                (opcode == scsi::Opcode::READ_16)) {
              for (size_t i = 0; i < transfer_length; ++i) {
                last_transfer->data[i] =
                    static_cast<unsigned char>(((i * 31u) + cbw.bCBWLUN) ^ 0x5Au);
              }
              // Push reply
              pending_packets.push_back(last_transfer);
            } else if ((opcode == scsi::Opcode::WRITE_10) || (opcode == scsi::Opcode::WRITE_12) ||
                       (opcode == scsi::Opcode::WRITE_16)) {
              pending_write = transfer_length;
              pending_write_offset = 0;
            }
            enqueue_csw(CSW_SUCCESS);
          }
        };
        auto opcode = static_cast<scsi::Opcode>(cbw.CBWCB[0]);
        switch (opcode) {
          case scsi::Opcode::WRITE_16:
          case scsi::Opcode::READ_16: {
            scsi::Read16CDB cmd;  // struct-wise equivalent to scsi::Write16CDB here.
            memcpy(&cmd, cbw.CBWCB, sizeof(cmd));
            transfer_blocks = be32toh(cmd.transfer_length);
            transfer_offset = be64toh(cmd.logical_block_address);
            transfer_type = opcode;
            data_transfer();
            return {.status = ZX_OK, .actual = in_data.size()};
          }
          case scsi::Opcode::WRITE_12:
          case scsi::Opcode::READ_12: {
            scsi::Read12CDB cmd;  // struct-wise equivalent to scsi::Write12CDB here.
            memcpy(&cmd, cbw.CBWCB, sizeof(cmd));
            transfer_blocks = be32toh(cmd.transfer_length);
            transfer_offset = be32toh(cmd.logical_block_address);
            transfer_type = opcode;
            data_transfer();
            return {.status = ZX_OK, .actual = in_data.size()};
          }
          case scsi::Opcode::WRITE_10:
          case scsi::Opcode::READ_10: {
            scsi::Read10CDB cmd;  // struct-wise equivalent to scsi::Write10CDB here.
            memcpy(&cmd, cbw.CBWCB, sizeof(cmd));
            transfer_blocks = be16toh(cmd.transfer_length);
            transfer_offset = be32toh(cmd.logical_block_address);
            transfer_type = opcode;
            data_transfer();
            return {.status = ZX_OK, .actual = in_data.size()};
          }
          case scsi::Opcode::SYNCHRONIZE_CACHE_10: {
            transfer_lun = cbw.bCBWLUN;
            transfer_type = opcode;
            enqueue_csw(CSW_SUCCESS);
            return {.status = ZX_OK, .actual = in_data.size()};
          }
          case scsi::Opcode::UNMAP: {
            fbl::Array<unsigned char> transfer(new unsigned char[24](), 24);
            last_transfer = fbl::MakeRefCounted<Packet>(std::move(transfer));
            pending_write = 24;
            pending_write_offset = 0;
            transfer_lun = cbw.bCBWLUN;
            transfer_type = opcode;
            enqueue_csw(CSW_SUCCESS);
            return {.status = ZX_OK, .actual = in_data.size()};
          }
          case scsi::Opcode::INQUIRY: {
            scsi::InquiryCDB cmd;
            memcpy(&cmd, cbw.CBWCB, sizeof(cmd));

            // Push reply
            fbl::Array<unsigned char> reply;
            if (!cmd.reserved_and_evpd) {
              reply.reset(new unsigned char[UMS_INQUIRY_TRANSFER_LENGTH](),
                          UMS_INQUIRY_TRANSFER_LENGTH);
              reply[0] = 0;     // Peripheral Device Type: Direct access block device
              reply[1] = 0x80;  // Removable
              reply[2] = 6;     // Version SPC-4
              reply[3] = 0x12;  // Response Data Format
              memcpy(reply.data() + 8, "Google  ", 8);
              memcpy(reply.data() + 16, "Zircon UMS      ", 16);
              memcpy(reply.data() + 32, "1.00", 4);
            } else if (cmd.page_code == scsi::InquiryCDB::kPageListVpdPageCode) {
              scsi::VPDPageList vpd_page_list = {};
              vpd_page_list.peripheral_qualifier_device_type = 0;
              vpd_page_list.page_code = 0x00;
              vpd_page_list.page_length = 2;
              vpd_page_list.pages[0] = scsi::InquiryCDB::kBlockLimitsVpdPageCode;
              vpd_page_list.pages[1] = scsi::InquiryCDB::kLogicalBlockProvisioningVpdPageCode;
              reply.reset(new unsigned char[sizeof(vpd_page_list)], sizeof(vpd_page_list));
              memcpy(reply.data(), &vpd_page_list, sizeof(vpd_page_list));
            } else if (cmd.page_code == scsi::InquiryCDB::kBlockLimitsVpdPageCode) {
              scsi::VPDBlockLimits block_limits = {};
              block_limits.peripheral_qualifier_device_type = 0;
              block_limits.page_code = scsi::InquiryCDB::kBlockLimitsVpdPageCode;
              block_limits.maximum_unmap_lba_count = htobe32(UINT32_MAX);
              reply.reset(new unsigned char[sizeof(block_limits)], sizeof(block_limits));
              memcpy(reply.data(), &block_limits, sizeof(block_limits));
            } else if (cmd.page_code == scsi::InquiryCDB::kLogicalBlockProvisioningVpdPageCode) {
              scsi::VPDLogicalBlockProvisioning provisioning = {};
              provisioning.peripheral_qualifier_device_type = 0;
              provisioning.page_code = scsi::InquiryCDB::kLogicalBlockProvisioningVpdPageCode;
              provisioning.set_lbpu(true);
              provisioning.set_provisioning_type(0x02);  // The logical unit is thin provisioned
              reply.reset(new unsigned char[sizeof(provisioning)], sizeof(provisioning));
              memcpy(reply.data(), &provisioning, sizeof(provisioning));
            } else {
              return {.status = ZX_ERR_NOT_SUPPORTED, .actual = 0};
            }
            enqueue_reply(std::move(reply));
            enqueue_csw(CSW_SUCCESS);
            return {.status = ZX_OK, .actual = in_data.size()};
          }
          case scsi::Opcode::TEST_UNIT_READY: {
            enqueue_csw(tur_csw_status.value_or(CSW_SUCCESS));
            return {.status = ZX_OK, .actual = in_data.size()};
          }
          case scsi::Opcode::READ_CAPACITY_16: {
            if (cbw.bCBWLUN == 1) {
              // Push reply
              fbl::Array<unsigned char> reply(
                  new unsigned char[sizeof(scsi::ReadCapacity16ParameterData)],
                  sizeof(scsi::ReadCapacity16ParameterData));
              scsi::ReadCapacity16ParameterData scsi = {};
              scsi.block_length_in_bytes = htobe32(kBlockSize);
              scsi.returned_logical_block_address =
                  htobe64((976562L * (1 + cbw.bCBWLUN)) + UINT32_MAX);
              memcpy(reply.data(), &scsi, sizeof(scsi));
              enqueue_reply(std::move(reply));
              enqueue_csw(CSW_SUCCESS);
            }
            return {.status = ZX_OK, .actual = in_data.size()};
          }
          case scsi::Opcode::READ_CAPACITY_10: {
            // Push reply
            fbl::Array<unsigned char> reply(
                new unsigned char[sizeof(scsi::ReadCapacity10ParameterData)],
                sizeof(scsi::ReadCapacity10ParameterData));
            scsi::ReadCapacity10ParameterData scsi = {};
            scsi.block_length_in_bytes = htobe32(kBlockSize);
            scsi.returned_logical_block_address = htobe32(976562 * (1 + cbw.bCBWLUN));
            if (cbw.bCBWLUN == 1) {
              scsi.returned_logical_block_address = -1;
            }
            memcpy(reply.data(), &scsi, sizeof(scsi));
            enqueue_reply(std::move(reply));
            enqueue_csw(CSW_SUCCESS);
            return {.status = ZX_OK, .actual = in_data.size()};
          }
          case scsi::Opcode::MODE_SENSE_6: {
            scsi::ModeSense6CDB cmd;
            memcpy(&cmd, cbw.CBWCB, sizeof(cmd));
            // Push reply
            switch (cmd.page_code()) {
              case scsi::PageCode::kAllPageCode: {
                fbl::Array<unsigned char> reply(
                    new unsigned char[sizeof(scsi::Mode6ParameterHeader)],
                    sizeof(scsi::Mode6ParameterHeader));
                scsi::Mode6ParameterHeader mode_page = {};
                mode_page.set_dpo_fua_available(true);
                mode_page.set_write_protected(false);
                memcpy(reply.data(), &mode_page, sizeof(mode_page));
                enqueue_reply(std::move(reply));
                enqueue_csw(CSW_SUCCESS);
                return {.status = ZX_OK, .actual = in_data.size()};
              }
              case scsi::PageCode::kCachingPageCode: {
                if (failure_mode == RejectCacheCbw) {
                  return {.status = ZX_ERR_IO_REFUSED, .actual = 0};
                }
                if (failure_mode == RejectCacheDataStage) {
                  pending_packets.push_back(fbl::MakeRefCounted<Packet>());
                  return {.status = ZX_OK, .actual = in_data.size()};
                }
                size_t mode_page_size =
                    sizeof(scsi::Mode6ParameterHeader) + sizeof(scsi::CachingModePage);
                fbl::Array<unsigned char> reply(new unsigned char[mode_page_size], mode_page_size);
                scsi::CachingModePage mode_page = {};
                mode_page.set_page_code(std::to_underlying(scsi::PageCode::kCachingPageCode));
                mode_page.set_write_cache_enabled(true);
                memset(reply.data(), 0, mode_page_size);
                memcpy(reply.data() + sizeof(scsi::Mode6ParameterHeader), &mode_page,
                       sizeof(mode_page));
                enqueue_reply(std::move(reply));
                enqueue_csw(CSW_SUCCESS);
                return {.status = ZX_OK, .actual = in_data.size()};
              }
              default:
                return {.status = ZX_OK, .actual = in_data.size()};
            }
          }
          case scsi::Opcode::REQUEST_SENSE: {
            scsi::RequestSenseCDB cmd;
            memcpy(&cmd, cbw.CBWCB, sizeof(cmd));
            // Push reply
            fbl::Array<unsigned char> reply(new unsigned char[cmd.allocation_length](),
                                            cmd.allocation_length);
            scsi::FixedFormatSenseDataHeader sense_data = {};
            sense_data.set_response_code(scsi::SenseDataResponseCodes::kFixedCurrentInformation);
            sense_data.set_valid(0);
            sense_data.set_sense_key(scsi::SenseKey::NO_SENSE);
            memcpy(reply.data(), &sense_data, sizeof(sense_data));
            enqueue_reply(std::move(reply));
            enqueue_csw(CSW_SUCCESS);
            return {.status = ZX_OK, .actual = in_data.size()};
          }
          default:
            // Unexpected SCSI command
            ADD_FAILURE();
            return {.status = ZX_ERR_NOT_SUPPORTED, .actual = 0};
        }
      }
      default:
        csw.bmCSWStatus = CSW_FAILED;
        return {.status = ZX_ERR_IO, .actual = 0};
    }
  }
};

class TestUsbMassStorageDevice : public ums::UsbMassStorageDevice {
 public:
  explicit TestUsbMassStorageDevice() : UsbMassStorageDevice() {
    timer_ = fbl::MakeRefCounted<FakeTimer>();
    timer_->set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
      if (duration == 0) {
        has_zero_duration_ = true;
      }
      return sync_completion_wait(completion, ZX_TIME_INFINITE);
    });
    set_waiter(timer_);
  }

  void Stop(fdf::StopCompleter completer) override {
    EXPECT_FALSE(has_zero_duration_);
    std::thread unpause_thread;
    if (on_stop_) {
      unpause_thread = std::thread([this] {
        while (!is_dead()) {
          zx::nanosleep(zx::deadline_after(zx::msec(1)));
        }
        on_stop_();
      });
    }
    UsbMassStorageDevice::Stop(std::move(completer));
    if (unpause_thread.joinable()) {
      unpause_thread.join();
    }
  }

  void set_on_stop(fit::function<void()> on_stop) { on_stop_ = std::move(on_stop); }
  void set_after_infinite_wait(fit::function<void()> hook) {
    timer_->set_after_infinite_wait(std::move(hook));
  }
  size_t BulkOutInFlightCount() { return bulk_out_in_flight_count(); }

  void WaitForWorkerParked() { timer_->WaitUntilParked(); }

  void SignalWorker() { SignalTxnCompletion(); }

  void TriggerWorkerTimeout() {
    timer_->set_simulate_timeout(true);
    SignalTxnCompletion();
  }

 private:
  fbl::RefPtr<FakeTimer> timer_;
  fit::function<void()> on_stop_;
  bool has_zero_duration_ = false;
};

class FakeUsbEndpoint : public fidl::Server<fendpoint::Endpoint> {
 public:
  FakeUsbEndpoint(Context* context, bool is_in) : context_(context), is_in_(is_in) {}

  ~FakeUsbEndpoint() override {
    for (const auto& [_, vmo] : registered_vmos_) {
      zx::vmar::root_self()->unmap(vmo.addr, vmo.size);
    }
    registered_vmos_.clear();
  }

  void Bind(async_dispatcher_t* dispatcher, fidl::ServerEnd<fendpoint::Endpoint> server_end) {
    unbound_.Reset();
    binding_.emplace(dispatcher, std::move(server_end), this, [this](fidl::UnbindInfo) {
      held_requests_.clear();
      unbind_count_++;
      unbound_.Signal();
    });
  }

  libsync::Completion* unbound_completion() { return &unbound_; }

  void Disconnect() {
    held_requests_.clear();
    if (binding_.has_value()) {
      binding_->Close(ZX_ERR_PEER_CLOSED);
      binding_.reset();
    }
  }

  void HoldNextRequest(libsync::Completion* on_held) {
    hold_next_request_ = true;
    on_held_ = on_held;
  }

  void CompleteHeldRequests(zx_status_t status) {
    std::vector<fendpoint::Completion> completions;
    completions.reserve(held_requests_.size());
    for (auto& req : held_requests_) {
      completions.emplace_back(std::move(
          fendpoint::Completion().request(std::move(req)).status(status).transfer_size(0)));
    }
    held_requests_.clear();
    if (!completions.empty() && binding_.has_value()) {
      (void)fidl::SendEvent(*binding_)->OnCompletion(std::move(completions));
    }
  }

  void SetCancelAllStatus(zx_status_t status) { cancel_all_status_ = status; }

  uint32_t cancel_all_count() const { return cancel_all_count_; }
  uint32_t unbind_count() const { return unbind_count_; }

  void GetInfo(GetInfoCompleter::Sync& completer) override {
    completer.Reply(fit::ok(fendpoint::EndpointInfo::WithBulk(
        fendpoint::BulkEndpointInfo().supports_scatter_gather(true))));
  }

  void GetAlignmentInfo(GetAlignmentInfoCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }

  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
    std::vector<fendpoint::VmoHandle> handles;
    for (auto& info : request.vmo_ids()) {
      const auto& opt_id = info.id();
      const auto& opt_size = info.size();
      if (!opt_id.has_value() || !opt_size.has_value() || *opt_size == 0 ||
          registered_vmos_.contains(*opt_id)) {
        continue;
      }
      const frequest::VmoId id = *opt_id;
      const uint64_t size = *opt_size;
      zx::vmo vmo;
      if (zx::vmo::create(size, 0, &vmo) != ZX_OK) {
        continue;
      }
      zx_vaddr_t addr = 0;
      if (zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0, size, &addr) !=
          ZX_OK) {
        continue;
      }
      registered_vmos_.emplace(id, MappedVmo{.addr = addr, .size = size});
      handles.emplace_back(std::move(fendpoint::VmoHandle().id(id).vmo(std::move(vmo))));
    }
    completer.Reply({std::move(handles)});
  }

  void UnregisterVmos(UnregisterVmosRequest& request,
                      UnregisterVmosCompleter::Sync& completer) override {
    std::vector<frequest::VmoId> failed_ids;
    std::vector<zx_status_t> errors;
    for (frequest::VmoId id : request.vmo_ids()) {
      auto it = registered_vmos_.find(id);
      if (it == registered_vmos_.end()) {
        failed_ids.push_back(id);
        errors.push_back(ZX_ERR_NOT_FOUND);
        continue;
      }
      zx::vmar::root_self()->unmap(it->second.addr, it->second.size);
      registered_vmos_.erase(it);
    }
    completer.Reply({std::move(failed_ids), std::move(errors)});
  }

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    std::vector<fendpoint::Completion> completions;
    for (auto& req : request.req()) {
      if (hold_next_request_) {
        hold_next_request_ = false;
        held_requests_.push_back(std::move(req));
        if (on_held_ != nullptr) {
          on_held_->Signal();
          on_held_ = nullptr;
        }
        continue;
      }

      const auto& opt_data = req.data();
      if (!opt_data.has_value() || opt_data->size() != 1) {
        completions.emplace_back(std::move(fendpoint::Completion()
                                               .request(std::move(req))
                                               .status(ZX_ERR_INVALID_ARGS)
                                               .transfer_size(0)));
        continue;
      }
      const frequest::BufferRegion& region = (*opt_data)[0];
      const auto& opt_vmo_id = region.vmo_id();
      const auto& opt_size = region.size();
      if (!opt_vmo_id.has_value() || !opt_size.has_value() || *opt_size == 0) {
        completions.emplace_back(std::move(fendpoint::Completion()
                                               .request(std::move(req))
                                               .status(ZX_ERR_INVALID_ARGS)
                                               .transfer_size(0)));
        continue;
      }
      auto it = registered_vmos_.find(*opt_vmo_id);
      if (it == registered_vmos_.end()) {
        completions.emplace_back(std::move(fendpoint::Completion()
                                               .request(std::move(req))
                                               .status(ZX_ERR_NOT_FOUND)
                                               .transfer_size(0)));
        continue;
      }
      const uint64_t offset = region.offset().value_or(0);
      const uint64_t size = *opt_size;
      if (offset > it->second.size || size > it->second.size - offset) {
        completions.emplace_back(std::move(fendpoint::Completion()
                                               .request(std::move(req))
                                               .status(ZX_ERR_OUT_OF_RANGE)
                                               .transfer_size(0)));
        continue;
      }

      uint8_t* ptr = reinterpret_cast<uint8_t*>(it->second.addr) + offset;
      TransferResult result;
      if (is_in_) {
        result =
            context_->HandleBulkIn(size, [ptr](const void* src, size_t n) { memcpy(ptr, src, n); });
      } else {
        result = context_->HandleBulkOut({ptr, size});
      }
      completions.emplace_back(std::move(fendpoint::Completion()
                                             .request(std::move(req))
                                             .status(result.status)
                                             .transfer_size(result.actual)));
    }

    if (!completions.empty() && binding_.has_value()) {
      (void)fidl::SendEvent(*binding_)->OnCompletion(std::move(completions));
    }
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override {
    cancel_all_count_++;
    if (cancel_all_status_ != ZX_OK) {
      // Simulate a host controller (e.g. xHCI) returning an error without completing held
      // requests or closing the endpoint channel.
      completer.Reply(fit::as_error(cancel_all_status_));
      return;
    }
    std::vector<fendpoint::Completion> completions;
    completions.reserve(held_requests_.size());
    for (auto& req : held_requests_) {
      completions.emplace_back(std::move(fendpoint::Completion()
                                             .request(std::move(req))
                                             .status(ZX_ERR_CANCELED)
                                             .transfer_size(0)));
    }
    held_requests_.clear();
    if (!completions.empty() && binding_.has_value()) {
      (void)fidl::SendEvent(*binding_)->OnCompletion(std::move(completions));
    }
    completer.Reply(fit::ok());
  }

 private:
  struct MappedVmo {
    zx_vaddr_t addr;
    size_t size;
  };

  Context* const context_;
  const bool is_in_;
  std::optional<fidl::ServerBinding<fendpoint::Endpoint>> binding_;
  std::map<frequest::VmoId, MappedVmo> registered_vmos_;
  bool hold_next_request_ = false;
  libsync::Completion* on_held_ = nullptr;
  std::vector<frequest::Request> held_requests_;
  zx_status_t cancel_all_status_ = ZX_OK;
  uint32_t cancel_all_count_ = 0;
  uint32_t unbind_count_ = 0;
  libsync::Completion unbound_;
};

class FakeUsbServer : public fidl::Server<fusb::Usb> {
 public:
  explicit FakeUsbServer(Context* context)
      : context_(context),
        bulk_in_ep_(context, /*is_in=*/true),
        bulk_out_ep_(context, /*is_in=*/false) {}

  fusb::UsbService::InstanceHandler GetInstanceHandler(async_dispatcher_t* dispatcher) {
    dispatcher_ = dispatcher;
    return fusb::UsbService::InstanceHandler({
        .device = bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure),
    });
  }

  FakeUsbEndpoint& bulk_in_ep() { return bulk_in_ep_; }
  FakeUsbEndpoint& bulk_out_ep() { return bulk_out_ep_; }
  async_dispatcher_t* dispatcher() const { return dispatcher_; }

  void SetConnectToEndpointStatus(uint8_t ep_addr, zx_status_t status) {
    connect_status_overrides_[ep_addr] = status;
  }

  void ClearConnectToEndpointOverrides() { connect_status_overrides_.clear(); }

  void ConnectToEndpoint(ConnectToEndpointRequest& request,
                         ConnectToEndpointCompleter::Sync& completer) override {
    if (auto it = connect_status_overrides_.find(request.ep_addr());
        it != connect_status_overrides_.end()) {
      completer.Reply(fit::as_error(it->second));
      return;
    }
    if (request.ep_addr() == kBulkInAddr) {
      bulk_in_ep_.Bind(dispatcher_, std::move(request.ep()));
      completer.Reply(fit::ok());
    } else if (request.ep_addr() == kBulkOutAddr) {
      bulk_out_ep_.Bind(dispatcher_, std::move(request.ep()));
      completer.Reply(fit::ok());
    } else {
      completer.Reply(fit::as_error(ZX_ERR_NOT_FOUND));
    }
  }

  void GetDeviceSpeed(GetDeviceSpeedCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void GetDeviceId(GetDeviceIdCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void GetDeviceDescriptor(GetDeviceDescriptorCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void GetConfigurationDescriptor(GetConfigurationDescriptorRequest& request,
                                  GetConfigurationDescriptorCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetDescriptors(GetDescriptorsCompleter::Sync& completer) override {
    if (context_->get_descriptors_status != ZX_OK) {
      completer.Reply(fit::as_error(context_->get_descriptors_status));
      return;
    }
    const auto* bytes = static_cast<const uint8_t*>(context_->descs);
    std::vector<uint8_t> descriptors(bytes, bytes + context_->desc_length);
    completer.Reply(
        fit::ok(fusb::UsbGetDescriptorsResponse{{.descriptors = std::move(descriptors)}}));
  }
  void GetStringDescriptor(GetStringDescriptorRequest& request,
                           GetStringDescriptorCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetConfiguration(GetConfigurationCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void SetConfiguration(SetConfigurationRequest& request,
                        SetConfigurationCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void ControlTransfer(ControlTransferRequest& request,
                       ControlTransferCompleter::Sync& completer) override {
    const fdescriptor::UsbSetup& setup = request.setup();
    if (usb_request_is_in(setup.bm_request_type())) {
      if (!request.write_data().empty()) {
        completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
        return;
      }
      if (setup.bm_request_type() == kClassInterfaceIn &&
          setup.b_request() == fidl::ToUnderlying(fdescriptor::MscRequest::kGetMaxLun)) {
        if (setup.w_value() != 0) {
          completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
          return;
        }
        context_->last_get_max_lun_index = setup.w_index();
        if (context_->get_max_lun_status != ZX_OK) {
          completer.Reply(fit::as_error(context_->get_max_lun_status));
          return;
        }
        if (context_->get_max_lun_read_data.has_value()) {
          completer.Reply(fit::ok(
              fusb::UsbControlTransferResponse{{.read_data = *context_->get_max_lun_read_data}}));
          return;
        }
        std::vector<uint8_t> read_data;
        if (setup.w_length() > 0) {
          read_data.push_back(1);  // Max lun number
        }
        completer.Reply(
            fit::ok(fusb::UsbControlTransferResponse{{.read_data = std::move(read_data)}}));
        return;
      }
      completer.Reply(fit::as_error(ZX_ERR_IO_REFUSED));
      return;
    }

    if (request.write_data().size() != setup.w_length()) {
      completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
      return;
    }
    if (setup.bm_request_type() == kClassInterfaceOut &&
        setup.b_request() == fidl::ToUnderlying(fdescriptor::MscRequest::kReset)) {
      if (setup.w_value() != 0 || setup.w_length() != 0) {
        completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
        return;
      }
      context_->reset_device_count++;
      context_->last_reset_device_index = setup.w_index();
      completer.Reply(fit::ok(fusb::UsbControlTransferResponse{{.read_data = {}}}));
      return;
    }
    if (setup.bm_request_type() == kStandardEndpointOut &&
        setup.b_request() == fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature) &&
        setup.w_value() == fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt)) {
      if (setup.w_length() != 0 || setup.w_index() == 0) {
        completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
        return;
      }
      context_->clear_halt_count++;
      context_->cleared_endpoints.push_back(static_cast<uint8_t>(setup.w_index()));
      completer.Reply(fit::ok(fusb::UsbControlTransferResponse{{.read_data = {}}}));
      return;
    }
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void EnableEndpoint(EnableEndpointRequest& request,
                      EnableEndpointCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void ResetEndpoint(ResetEndpointRequest& request,
                     ResetEndpointCompleter::Sync& completer) override {
    context_->reset_endpoint_count++;
    context_->last_reset_endpoint_addr = request.ep_address();
    context_->reset_endpoints.push_back(request.ep_address());
    if (context_->reset_endpoint_status.has_value()) {
      completer.Reply(fit::as_error(*context_->reset_endpoint_status));
      return;
    }
    completer.Reply(fit::ok());
  }
  void GetCurrentFrame(GetCurrentFrameCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void GetMaxTransferSize(GetMaxTransferSizeRequest& request,
                          GetMaxTransferSizeCompleter::Sync& completer) override {
    if (context_->get_max_transfer_size_status.has_value()) {
      completer.Reply(fit::as_error(*context_->get_max_transfer_size_status));
      return;
    }
    switch (request.ep_address()) {
      case kBulkOutAddr:
      case kBulkInAddr:
        // 10MB transfer size (to test large transfers)
        // (is this even possible in real hardware?)
        completer.Reply(
            fit::ok(fusb::UsbGetMaxTransferSizeResponse{{.size = uint64_t{1000} * 1000 * 10}}));
        return;
      default:
        completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
        return;
    }
  }
  void handle_unknown_method(fidl::UnknownMethodMetadata<fusb::Usb> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

 private:
  Context* const context_;
  async_dispatcher_t* dispatcher_ = nullptr;
  fidl::ServerBindingGroup<fusb::Usb> bindings_;
  FakeUsbEndpoint bulk_in_ep_;
  FakeUsbEndpoint bulk_out_ep_;
  std::map<uint8_t, zx_status_t> connect_status_overrides_;
};

class Environment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    return to_driver_vfs.AddService<fusb::UsbService>(
        usb_fidl_server_.GetInstanceHandler(dispatcher));
  }

  Context& context() { return context_; }
  FakeUsbServer& usb_fidl_server() { return usb_fidl_server_; }

 private:
  Context context_;
  FakeUsbServer usb_fidl_server_{&context_};
};

class TestConfig final {
 public:
  using DriverType = TestUsbMassStorageDevice;
  using EnvironmentType = Environment;
};

class UmsTest : public ::testing::Test {
 public:
  void SetUp() override {
    driver_stopped_ = false;
    driver_ = nullptr;
    driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
      env.context().pending_in_offset = 0;
      env.context().pending_write = 0;
      env.context().pending_write_offset = 0;
      env.context().failure_mode = NoFault;
      env.context().csw.dCSWSignature = htole32(CSW_SIGNATURE);
      env.context().csw.bmCSWStatus = CSW_SUCCESS;
      env.context().descs = &kDescriptors;
      env.context().desc_length = sizeof(kDescriptors);
      env.context().get_descriptors_status = ZX_OK;
      env.context().get_max_lun_status = ZX_OK;
      env.context().get_max_lun_read_data = std::nullopt;
      env.context().reset_endpoint_status = std::nullopt;
      env.context().get_max_transfer_size_status = std::nullopt;
      env.context().last_reset_endpoint_addr = 0xff;
      env.context().last_reset_device_index = std::nullopt;
      env.context().cleared_endpoints.clear();
      env.context().reset_endpoints.clear();
      env.context().on_request_queue = nullptr;
      env.context().on_cbw = nullptr;
      env.context().tur_csw_status = std::nullopt;
      env.context().stall_next_csw_count = 0;
      env.context().truncate_next_csw_size = std::nullopt;
      env.context().max_next_bulk_in_len = std::nullopt;
      env.context().reset_endpoint_count = 0;
      env.context().clear_halt_count = 0;
      env.context().reset_device_count = 0;
      env.usb_fidl_server().ClearConnectToEndpointOverrides();
    });
  }

  fdf_testing::BackgroundDriverTest<TestConfig>& driver_test() { return driver_test_; }

  void TearDown() override {
    if (!driver_stopped_) {
      zx::result<> result = driver_test().StopDriver();
      ASSERT_OK(result);
    }
  }

 protected:
  bool driver_stopped_ = false;
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test_;
  TestUsbMassStorageDevice* driver_ = nullptr;

  void StartDriver(ErrorInjection inject_failure = NoFault) {
    driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
      // Device parameters for physical (parent) device
      env.context().failure_mode = inject_failure;
    });

    zx::result<> result = driver_test().StartDriver();
    ASSERT_OK(result);

    size_t num_devs = 0;
    driver_test().RunInDriverContext([&](TestUsbMassStorageDevice& driver) {
      driver_ = &driver;
      num_devs = driver.block_devs().size();
    });
    ASSERT_GE(num_devs, size_t{2});
  }

  std::vector<std::string> GetDeviceNames() {
    std::vector<std::string> names;
    driver_test().RunInDriverContext([&](TestUsbMassStorageDevice& driver) {
      for (const auto& block_dev : driver.block_devs()) {
        if (block_dev) {
          names.push_back(block_dev->DeviceName().c_str());
        }
      }
    });
    return names;
  }

  void ConnectLun(size_t lun_index, std::unique_ptr<block_client::RemoteBlockDevice>* out_client) {
    std::vector<std::string> dev_names = GetDeviceNames();
    ASSERT_GT(dev_names.size(), lun_index);
    zx::result client_end =
        driver_test().Connect<fuchsia_hardware_block_volume::Service::Volume>(dev_names[lun_index]);
    ASSERT_OK(client_end);
    zx::result client = block_client::RemoteBlockDevice::Create(std::move(client_end.value()));
    ASSERT_OK(client);
    *out_client = std::move(client.value());
  }

  struct HeldFlushRequest {
    std::unique_ptr<block_client::RemoteBlockDevice> client;
    BlockFifoRequest request = {
        .command = {.opcode = BLOCK_OPCODE_FLUSH},
        .vmoid = BLOCK_VMOID_INVALID,
        .length = 0,
        .vmo_offset = 0,
        .dev_offset = 0,
    };
    std::atomic<zx_status_t> status = ZX_OK;
    std::thread thread;

    void Join() {
      if (thread.joinable()) {
        thread.join();
      }
    }
    ~HeldFlushRequest() { Join(); }
  };

  void StartHeldFlushOnBulkOut(HeldFlushRequest* out) {
    ASSERT_NO_FATAL_FAILURE(ConnectLun(0, &out->client));
    libsync::Completion request_held;
    driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
      env.usb_fidl_server().bulk_out_ep().HoldNextRequest(&request_held);
    });
    out->thread =
        std::thread([out] { out->status = out->client->FifoTransaction(&out->request, 1); });
    request_held.Wait();
  }
};

// UMS read test
// This test validates the read functionality on multiple LUNS of a USB mass storage device.
TEST_F(UmsTest, TestRead) {
  StartDriver();
  fzl::VmoMapper mapper;
  zx::vmo vmo;
  ASSERT_OK(mapper.CreateAndMap(70 * 1024 * 1024, ZX_VM_PERM_READ, nullptr, &vmo));

  // Perform read transactions
  uint32_t lun = 0;
  for (const std::string& dev_name : GetDeviceNames()) {
    auto client_end =
        driver_test().Connect<fuchsia_hardware_block_volume::Service::Volume>(dev_name.c_str());
    ASSERT_OK(client_end);
    auto client = block_client::RemoteBlockDevice::Create(std::move(client_end.value())).value();

    storage::Vmoid owned_vmoid;
    ASSERT_OK(client->BlockAttachVmo(vmo, &owned_vmoid));

    const uint64_t length = (lun + 1) * 65534;
    BlockFifoRequest request = {
        .command = {.opcode = BLOCK_OPCODE_READ},
        .vmoid = owned_vmoid.get(),
        .length = static_cast<uint32_t>(length),
        .vmo_offset = 0,
        .dev_offset = lun,
    };

    ASSERT_OK(client->FifoTransaction(&request, 1));

    driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
      EXPECT_EQ(lun, env.context().transfer_lun);
      const scsi::Opcode xfer_type = lun == 1 ? scsi::Opcode::READ_16 : scsi::Opcode::READ_10;
      EXPECT_EQ(xfer_type, env.context().transfer_type);
      EXPECT_EQ(0, memcmp(mapper.start(), env.context().last_transfer->data.data(),
                          env.context().last_transfer->data.size()));
    });

    ASSERT_OK(client->BlockDetachVmo(std::move(owned_vmoid)));
    ++lun;
  }
}

// This test validates the write functionality on multiple LUNS of a USB mass storage device.
TEST_F(UmsTest, TestWrite) {
  StartDriver();
  fzl::VmoMapper mapper;
  zx::vmo vmo;
  ASSERT_OK(
      mapper.CreateAndMap(70 * 1024 * 1024, ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, nullptr, &vmo));

  // Add "entropy" for write operation
  for (size_t i = 0; i < mapper.size() / sizeof(size_t); i++) {
    reinterpret_cast<size_t*>(mapper.start())[i] = i;
  }
  // Perform write transactions
  uint32_t lun = 0;
  for (const std::string& dev_name : GetDeviceNames()) {
    auto client_end =
        driver_test().Connect<fuchsia_hardware_block_volume::Service::Volume>(dev_name.c_str());
    ASSERT_OK(client_end);
    auto client = block_client::RemoteBlockDevice::Create(std::move(client_end.value())).value();

    storage::Vmoid owned_vmoid;
    ASSERT_OK(client->BlockAttachVmo(vmo, &owned_vmoid));

    const uint64_t length = (lun + 1) * 65534;
    BlockFifoRequest request = {
        .command = {.opcode = BLOCK_OPCODE_WRITE},
        .vmoid = owned_vmoid.get(),
        .length = static_cast<uint32_t>(length),
        .vmo_offset = 0,
        .dev_offset = lun,
    };

    ASSERT_OK(client->FifoTransaction(&request, 1));

    driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
      EXPECT_EQ(lun, env.context().transfer_lun);
      const scsi::Opcode xfer_type = lun == 1 ? scsi::Opcode::WRITE_16 : scsi::Opcode::WRITE_10;
      EXPECT_EQ(xfer_type, env.context().transfer_type);
      EXPECT_EQ(
          0, memcmp(mapper.start(), env.context().last_transfer->data.data(), length * kBlockSize));
    });

    ASSERT_OK(client->BlockDetachVmo(std::move(owned_vmoid)));
    ++lun;
  }
}

// This test validates the flush functionality on multiple LUNS of a USB mass storage device.
TEST_F(UmsTest, TestFlush) {
  StartDriver();

  // Perform flush transactions
  uint32_t lun = 0;
  for (const std::string& dev_name : GetDeviceNames()) {
    auto client_end =
        driver_test().Connect<fuchsia_hardware_block_volume::Service::Volume>(dev_name.c_str());
    ASSERT_OK(client_end);
    auto client = block_client::RemoteBlockDevice::Create(std::move(client_end.value())).value();

    BlockFifoRequest request = {
        .command = {.opcode = BLOCK_OPCODE_FLUSH},
        .vmoid = BLOCK_VMOID_INVALID,
        .length = 0,
        .vmo_offset = 0,
        .dev_offset = 0,
    };

    ASSERT_OK(client->FifoTransaction(&request, 1));

    driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
      EXPECT_EQ(lun, env.context().transfer_lun);
      EXPECT_EQ(scsi::Opcode::SYNCHRONIZE_CACHE_10, env.context().transfer_type);
    });
    ++lun;
  }
}

// This test validates the trim functionality on multiple LUNS of a USB mass storage device.
TEST_F(UmsTest, TestTrim) {
  StartDriver();

  // Perform trim transactions
  uint32_t lun = 0;
  for (const std::string& dev_name : GetDeviceNames()) {
    auto client_end =
        driver_test().Connect<fuchsia_hardware_block_volume::Service::Volume>(dev_name.c_str());
    ASSERT_OK(client_end);
    auto client = block_client::RemoteBlockDevice::Create(std::move(client_end.value())).value();

    BlockFifoRequest request = {
        .command = {.opcode = BLOCK_OPCODE_TRIM},
        .vmoid = BLOCK_VMOID_INVALID,
        .length = 1,
        .vmo_offset = 0,
        .dev_offset = 0,
    };

    ASSERT_OK(client->FifoTransaction(&request, 1));

    uint8_t expected_payload[sizeof(scsi::UnmapParameterListHeader) +
                             sizeof(scsi::UnmapBlockDescriptor)] = {};
    auto* hdr = reinterpret_cast<scsi::UnmapParameterListHeader*>(expected_payload);
    hdr->data_length = htobe16(sizeof(scsi::UnmapParameterListHeader) - sizeof(hdr->data_length) +
                               sizeof(scsi::UnmapBlockDescriptor));
    hdr->block_descriptor_data_length = htobe16(sizeof(scsi::UnmapBlockDescriptor));
    auto* desc = reinterpret_cast<scsi::UnmapBlockDescriptor*>(
        expected_payload + sizeof(scsi::UnmapParameterListHeader));
    desc->logical_block_address = htobe64(request.dev_offset);
    desc->blocks = htobe32(request.length);

    driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
      EXPECT_EQ(lun, env.context().transfer_lun);
      EXPECT_EQ(scsi::Opcode::UNMAP, env.context().transfer_type);
      EXPECT_EQ(0u, env.context().pending_write);
      ASSERT_NE(env.context().last_transfer, nullptr);
      ASSERT_EQ(sizeof(expected_payload), env.context().last_transfer->data.size());
      EXPECT_EQ(0, memcmp(expected_payload, env.context().last_transfer->data.data(),
                          sizeof(expected_payload)));
    });
    ++lun;
  }
}

TEST_F(UmsTest, CbwStallDoesNotFreezeDriver) { StartDriver(RejectCacheCbw); }

TEST_F(UmsTest, DataStageStallDoesNotFreezeDriver) { StartDriver(RejectCacheDataStage); }

// Verifies that pending transactions are drained and completed during driver shutdown,
// preventing a Use-After-Free or assertion failure when the block devices are destroyed.
TEST_F(UmsTest, PendingTransactionsDrainedOnDriverShutdown) {
  StartDriver();

  std::vector<std::string> dev_names = GetDeviceNames();
  ASSERT_FALSE(dev_names.empty());

  auto client_end =
      driver_test().Connect<fuchsia_hardware_block_volume::Service::Volume>(dev_names[0].c_str());
  ASSERT_OK(client_end);
  auto client = block_client::RemoteBlockDevice::Create(std::move(client_end.value())).value();

  libsync::Completion request_started;
  std::atomic<bool> allow_resume = false;
  std::atomic<bool> request_paused = false;

  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    env.context().on_request_queue = [&] {
      if (!request_paused.exchange(true)) {
        request_started.Signal();
        while (!allow_resume.load()) {
          zx::nanosleep(zx::deadline_after(zx::msec(1)));
        }
      }
    };
  });

  driver_test().RunInDriverContext([&](TestUsbMassStorageDevice& driver) {
    driver.set_on_stop([&] { allow_resume.store(true); });
  });

  BlockFifoRequest requests[2] = {
      {
          .command = {.opcode = BLOCK_OPCODE_FLUSH},
          .vmoid = BLOCK_VMOID_INVALID,
          .length = 0,
          .vmo_offset = 0,
          .dev_offset = 0,
      },
      {
          .command = {.opcode = BLOCK_OPCODE_FLUSH},
          .vmoid = BLOCK_VMOID_INVALID,
          .length = 0,
          .vmo_offset = 0,
          .dev_offset = 0,
      },
  };

  std::atomic<zx_status_t> txn_status = ZX_OK;
  std::thread client_thread([&] { txn_status = client->FifoTransaction(requests, 2); });

  // Wait for the first request to enter the USB queue and pause.
  request_started.Wait();

  // Verify that the second request is queued in queued_txns_.
  EXPECT_GE(driver_->queued_txns_count(), 1u);

  // Stop the driver. This marks the driver as dead, unpauses the in-flight request via on_stop,
  // drains the remaining queued request(s) before destroying the block devices, and shuts down.
  zx::result<> stop_result = driver_test().StopDriver();
  EXPECT_OK(stop_result);
  driver_stopped_ = true;

  client_thread.join();
  EXPECT_STATUS(txn_status.load(), ZX_ERR_IO_NOT_PRESENT);
}

// Verifies that when a LUN becomes unready and is torn down in CheckLunsReady,
// any pending transactions for that LUN in queued_txns_ are drained and completed
// before the BlockDevice is destroyed, preventing a Use-After-Free.
TEST_F(UmsTest, PendingTransactionsDrainedOnLunShutdown) {
  StartDriver();

  std::vector<std::string> dev_names = GetDeviceNames();
  ASSERT_GE(dev_names.size(), 2u);

  auto client1_end =
      driver_test().Connect<fuchsia_hardware_block_volume::Service::Volume>(dev_names[1].c_str());
  ASSERT_OK(client1_end);
  auto client1 = block_client::RemoteBlockDevice::Create(std::move(client1_end.value())).value();

  libsync::Completion tur_started;
  std::atomic<bool> allow_tur_resume = false;

  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    env.context().on_cbw = [&](const ums_cbw_t& cbw) {
      if (cbw.bCBWLUN == 1 &&
          static_cast<scsi::Opcode>(cbw.CBWCB[0]) == scsi::Opcode::TEST_UNIT_READY) {
        env.context().tur_csw_status = CSW_FAILED;
        tur_started.Signal();
        while (!allow_tur_resume.load()) {
          zx::nanosleep(zx::deadline_after(zx::msec(1)));
        }
      }
    };
  });

  // Trigger CheckLunsReady on a background thread. It will run TestUnitReady for LUN 1,
  // trigger on_cbw, and pause while holding luns_lock_.
  std::thread check_thread([&] {
    driver_test().RunInDriverContext(
        [&](TestUsbMassStorageDevice& driver) { EXPECT_OK(driver.CheckLunsReady()); });
  });

  tur_started.Wait();

  // While CheckLunsReady is paused holding luns_lock_, queue a transaction on LUN 1.
  BlockFifoRequest request = {
      .command = {.opcode = BLOCK_OPCODE_FLUSH},
      .vmoid = BLOCK_VMOID_INVALID,
      .length = 0,
      .vmo_offset = 0,
      .dev_offset = 0,
  };

  std::atomic<zx_status_t> txn_status = ZX_OK;
  std::thread client_thread([&] { txn_status = client1->FifoTransaction(&request, 1); });

  // Wait until the request is queued in queued_txns_.
  while (driver_->queued_txns_count() == 0) {
    zx::nanosleep(zx::deadline_after(zx::msec(1)));
  }
  EXPECT_GE(driver_->queued_txns_count(), 1u);

  // Resume TestUnitReady. CheckLunsReady will see LUN 1 is not ready, drain the queued
  // transaction for LUN 1 (completing it with ZX_ERR_IO_NOT_PRESENT), and tear down LUN 1.
  allow_tur_resume.store(true);

  check_thread.join();
  client_thread.join();

  driver_test().RunInEnvironmentTypeContext(
      [&](Environment& env) { env.context().on_cbw = nullptr; });

  EXPECT_STATUS(txn_status.load(), ZX_ERR_IO_NOT_PRESENT);
  driver_test().RunInDriverContext(
      [&](TestUsbMassStorageDevice& driver) { EXPECT_EQ(driver.block_devs()[1], nullptr); });
}

// Verifies that when a LUN becomes unready and begins teardown in CheckLunsReady,
// any new transactions arriving after initial draining are immediately failed
// and not queued, preventing deadlocks during ShutdownAsync.
TEST_F(UmsTest, NewRequestsFailDuringLunShutdown) {
  StartDriver();

  std::vector<std::string> dev_names = GetDeviceNames();
  ASSERT_GE(dev_names.size(), 2u);

  auto client1_end =
      driver_test().Connect<fuchsia_hardware_block_volume::Service::Volume>(dev_names[1].c_str());
  ASSERT_OK(client1_end);
  auto client1 = block_client::RemoteBlockDevice::Create(std::move(client1_end.value())).value();

  libsync::Completion pre_shutdown_started;
  std::atomic<bool> allow_shutdown_resume = false;

  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    env.context().on_cbw = [&](const ums_cbw_t& cbw) {
      if (cbw.bCBWLUN == 1 &&
          static_cast<scsi::Opcode>(cbw.CBWCB[0]) == scsi::Opcode::TEST_UNIT_READY) {
        env.context().tur_csw_status = CSW_FAILED;
      }
    };
  });

  driver_test().RunInDriverContext([&](TestUsbMassStorageDevice& driver) {
    driver.set_on_pre_shutdown([&](uint8_t lun) {
      if (lun == 1) {
        pre_shutdown_started.Signal();
        while (!allow_shutdown_resume.load()) {
          zx::nanosleep(zx::deadline_after(zx::msec(1)));
        }
      }
    });
  });

  // Trigger CheckLunsReady on a background thread. It will see LUN 1 is not ready,
  // mark LUN 1 to fail new requests, drain transactions, and pause at on_pre_shutdown.
  std::thread check_thread([&] {
    driver_test().RunInDriverContext(
        [&](TestUsbMassStorageDevice& driver) { EXPECT_OK(driver.CheckLunsReady()); });
  });

  pre_shutdown_started.Wait();

  // Issue a transaction on LUN 1 while it is in the middle of teardown (post-drain,
  // pre-ShutdownAsync).
  BlockFifoRequest request = {
      .command = {.opcode = BLOCK_OPCODE_FLUSH},
      .vmoid = BLOCK_VMOID_INVALID,
      .length = 0,
      .vmo_offset = 0,
      .dev_offset = 0,
  };

  std::atomic<zx_status_t> txn_status = ZX_OK;
  std::thread client_thread([&] { txn_status = client1->FifoTransaction(&request, 1); });

  // The request should complete immediately with ZX_ERR_IO_NOT_PRESENT without being queued.
  client_thread.join();
  EXPECT_STATUS(txn_status.load(), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(driver_->queued_txns_count(), 0u);

  // Resume CheckLunsReady to complete ShutdownAsync and device destruction.
  allow_shutdown_resume.store(true);

  check_thread.join();

  driver_test().RunInDriverContext(
      [&](TestUsbMassStorageDevice& driver) { driver.set_on_pre_shutdown(nullptr); });
  driver_test().RunInEnvironmentTypeContext(
      [&](Environment& env) { env.context().on_cbw = nullptr; });

  driver_test().RunInDriverContext(
      [&](TestUsbMassStorageDevice& driver) { EXPECT_EQ(driver.block_devs()[1], nullptr); });
}

TEST_F(UmsTest, GetMaxLunRoutesToCorrectInterface) {
  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    env.context().descs = &kDescriptorsInterface1;
    env.context().desc_length = sizeof(kDescriptorsInterface1);
  });
  StartDriver();
  driver_test().RunInEnvironmentTypeContext(
      [&](Environment& env) { EXPECT_EQ(1u, env.context().last_get_max_lun_index); });
}

TEST_F(UmsTest, GetMaxLunStallFallsBackToSingleLun) {
  driver_test().RunInEnvironmentTypeContext(
      [&](Environment& env) { env.context().get_max_lun_status = ZX_ERR_IO_REFUSED; });

  ASSERT_OK(driver_test().StartDriver());
  size_t num_devs = 0;
  driver_test().RunInDriverContext([&](TestUsbMassStorageDevice& driver) {
    driver_ = &driver;
    num_devs = driver.block_devs().size();
  });
  EXPECT_EQ(num_devs, 1u);
  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_EQ(env.context().reset_endpoint_count, 1u);
    EXPECT_EQ(env.context().last_reset_endpoint_addr, 0u);
  });
}

TEST_F(UmsTest, GetMaxLunStallToleratesResetEndpointInvalidArgs) {
  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    env.context().get_max_lun_status = ZX_ERR_IO_REFUSED;
    env.context().reset_endpoint_status = ZX_ERR_INVALID_ARGS;
  });

  ASSERT_OK(driver_test().StartDriver());
  size_t num_devs = 0;
  driver_test().RunInDriverContext([&](TestUsbMassStorageDevice& driver) {
    driver_ = &driver;
    num_devs = driver.block_devs().size();
  });
  EXPECT_EQ(num_devs, 1u);
}

TEST_F(UmsTest, GetMaxLunStallFailsOnResetEndpointIoError) {
  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    env.context().get_max_lun_status = ZX_ERR_IO_REFUSED;
    env.context().reset_endpoint_status = ZX_ERR_IO_NOT_PRESENT;
  });

  zx::result<> start_result = driver_test().StartDriver();
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(UmsTest, GetMaxLunWrongReadLengthFailsInit) {
  driver_test().RunInEnvironmentTypeContext(
      [&](Environment& env) { env.context().get_max_lun_read_data = std::vector<uint8_t>{}; });

  zx::result<> start_result = driver_test().StartDriver();
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_BAD_STATE);
}

TEST_F(UmsTest, GetMaxTransferSizeErrorFailsInit) {
  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    env.context().get_max_transfer_size_status = ZX_ERR_IO_NOT_PRESENT;
  });

  zx::result<> start_result = driver_test().StartDriver();
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(UmsTest, GetDescriptorsErrorFailsInit) {
  driver_test().RunInEnvironmentTypeContext(
      [&](Environment& env) { env.context().get_descriptors_status = ZX_ERR_BAD_STATE; });

  zx::result<> start_result = driver_test().StartDriver();
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_BAD_STATE);
}

TEST_F(UmsTest, PeriodicLunCheckOnlyOnTimeout) {
  StartDriver();

  // Wait for WorkerLoop to enter its initial timed Wait().
  driver_->WaitForWorkerParked();

  std::atomic<uint32_t> tur_count = 0;
  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    env.context().on_cbw = [&](const ums_cbw_t& cbw) {
      if (static_cast<scsi::Opcode>(cbw.CBWCB[0]) == scsi::Opcode::TEST_UNIT_READY) {
        tur_count.fetch_add(1);
      }
    };
  });

  // A plain signal with an empty queue should wake WorkerLoop with ZX_OK and not post
  // CheckLunsReady().
  driver_->SignalWorker();
  driver_->WaitForWorkerParked();
  driver_test().RunInDriverContext([](TestUsbMassStorageDevice&) {});
  EXPECT_EQ(tur_count.load(), 0u);

  // A timeout should wake WorkerLoop with ZX_ERR_TIMED_OUT and post CheckLunsReady().
  driver_->TriggerWorkerTimeout();
  driver_->WaitForWorkerParked();
  driver_test().RunInDriverContext([](TestUsbMassStorageDevice&) {});
  EXPECT_EQ(tur_count.load(), 2u);

  driver_test().RunInEnvironmentTypeContext(
      [&](Environment& env) { env.context().on_cbw = nullptr; });
}

TEST_F(UmsTest, StopCancelsInFlightTransfer) {
  StartDriver();

  HeldFlushRequest held;
  ASSERT_NO_FATAL_FAILURE(StartHeldFlushOnBulkOut(&held));

  // Stop() must cancel the in-flight bulk OUT request via CancelAll() and complete cleanly.
  EXPECT_OK(driver_test().StopDriver());
  driver_stopped_ = true;

  held.Join();
  EXPECT_STATUS(held.status.load(), ZX_ERR_CANCELED);
  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_GE(env.usb_fidl_server().bulk_in_ep().cancel_all_count(), 1u);
    EXPECT_GE(env.usb_fidl_server().bulk_out_ep().cancel_all_count(), 1u);
  });
}

TEST_F(UmsTest, PeerCloseUnblocksInFlightTransfer) {
  StartDriver();

  HeldFlushRequest held;
  ASSERT_NO_FATAL_FAILURE(StartHeldFlushOnBulkOut(&held));

  // Simulate abrupt USB disconnect by closing the bulk OUT endpoint channel.
  driver_test().RunInEnvironmentTypeContext(
      [&](Environment& env) { env.usb_fidl_server().bulk_out_ep().Disconnect(); });

  held.Join();
  EXPECT_STATUS(held.status.load(), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(UmsTest, ReadCswStallRecovery) {
  StartDriver();

  std::unique_ptr<block_client::RemoteBlockDevice> client;
  ASSERT_NO_FATAL_FAILURE(ConnectLun(0, &client));

  driver_test().RunInEnvironmentTypeContext(
      [&](Environment& env) { env.context().stall_next_csw_count = 1; });

  BlockFifoRequest request = {
      .command = {.opcode = BLOCK_OPCODE_FLUSH},
      .vmoid = BLOCK_VMOID_INVALID,
      .length = 0,
      .vmo_offset = 0,
      .dev_offset = 0,
  };

  ASSERT_OK(client->FifoTransaction(&request, 1));

  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_EQ(env.context().reset_endpoint_count, 1u);
    EXPECT_EQ(env.context().last_reset_endpoint_addr, kBulkInAddr);
    EXPECT_EQ(env.context().clear_halt_count, 1u);
    EXPECT_EQ(env.context().cleared_endpoints, std::vector<uint8_t>{kBulkInAddr});
  });
}

TEST_F(UmsTest, ReadCswDoubleStallResetsBothBulkEndpoints) {
  StartDriver();

  std::unique_ptr<block_client::RemoteBlockDevice> client;
  ASSERT_NO_FATAL_FAILURE(ConnectLun(0, &client));

  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    env.context().stall_next_csw_count = 2;
    // Mirror xHCI behavior for bulk OUT (which is not stalled).
    env.context().reset_endpoint_status = ZX_ERR_INVALID_ARGS;
  });

  BlockFifoRequest request = {
      .command = {.opcode = BLOCK_OPCODE_FLUSH},
      .vmoid = BLOCK_VMOID_INVALID,
      .length = 0,
      .vmo_offset = 0,
      .dev_offset = 0,
  };

  EXPECT_STATUS(client->FifoTransaction(&request, 1), ZX_ERR_IO_REFUSED);

  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_EQ(env.context().reset_device_count, 1u);
    EXPECT_EQ(env.context().cleared_endpoints,
              (std::vector<uint8_t>{kBulkInAddr, kBulkInAddr, kBulkOutAddr}));
    EXPECT_EQ(env.context().reset_endpoints,
              (std::vector<uint8_t>{kBulkInAddr, kBulkInAddr, kBulkOutAddr}));
    env.context().reset_endpoint_status = std::nullopt;
  });

  // Subsequent transactions must continue working after Reset() recovery.
  ASSERT_OK(client->FifoTransaction(&request, 1));
}

TEST_F(UmsTest, ResetToleratesNotSupportedAndStopsOnIoError) {
  StartDriver();

  std::unique_ptr<block_client::RemoteBlockDevice> client;
  ASSERT_NO_FATAL_FAILURE(ConnectLun(0, &client));

  BlockFifoRequest request = {
      .command = {.opcode = BLOCK_OPCODE_FLUSH},
      .vmoid = BLOCK_VMOID_INVALID,
      .length = 0,
      .vmo_offset = 0,
      .dev_offset = 0,
  };

  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    env.context().truncate_next_csw_size = 5;
    env.context().reset_endpoint_status = ZX_ERR_NOT_SUPPORTED;
  });
  EXPECT_STATUS(client->FifoTransaction(&request, 1), ZX_ERR_INTERNAL);

  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_EQ(env.context().cleared_endpoints, (std::vector<uint8_t>{kBulkInAddr, kBulkOutAddr}));
    EXPECT_EQ(env.context().reset_endpoints, (std::vector<uint8_t>{kBulkInAddr, kBulkOutAddr}));
    env.context().cleared_endpoints.clear();
    env.context().reset_endpoints.clear();
    env.context().truncate_next_csw_size = 5;
    env.context().reset_endpoint_status = ZX_ERR_IO_NOT_PRESENT;
  });
  EXPECT_STATUS(client->FifoTransaction(&request, 1), ZX_ERR_INTERNAL);

  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    // Failure on ResetEndpoint(bulk_in_addr_) aborts Reset() before clearing/resetting bulk OUT.
    EXPECT_EQ(env.context().cleared_endpoints, (std::vector<uint8_t>{kBulkInAddr}));
    EXPECT_EQ(env.context().reset_endpoints, (std::vector<uint8_t>{kBulkInAddr}));
  });
}

TEST_F(UmsTest, StopUnblocksWhenCancelAllFails) {
  StartDriver();

  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    env.usb_fidl_server().bulk_out_ep().SetCancelAllStatus(ZX_ERR_IO_NOT_PRESENT);
  });

  HeldFlushRequest held;
  ASSERT_NO_FATAL_FAILURE(StartHeldFlushOnBulkOut(&held));

  // Even when CancelAll() returns an error without sending OnCompletion or closing the channel,
  // Stop() must wake the active waiter and complete without deadlocking.
  EXPECT_OK(driver_test().StopDriver());
  driver_stopped_ = true;

  held.Join();
  EXPECT_STATUS(held.status.load(), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(UmsTest, InitRollbackAfterBulkInInit) {
  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    env.usb_fidl_server().SetConnectToEndpointStatus(kBulkOutAddr, ZX_ERR_NOT_FOUND);
  });

  // EndpointClient::Init maps ConnectToEndpoint domain errors to ZX_ERR_INTERNAL.
  zx::result<> start_result = driver_test().StartDriver();
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_INTERNAL);

  // Init() must roll back the already-initialized bulk IN endpoint cleanly via cleanup_on_error.
  libsync::Completion* bulk_in_unbound = nullptr;
  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_GE(env.usb_fidl_server().bulk_in_ep().cancel_all_count(), 1u);
    EXPECT_EQ(env.usb_fidl_server().bulk_out_ep().cancel_all_count(), 0u);
    bulk_in_unbound = env.usb_fidl_server().bulk_in_ep().unbound_completion();
  });
  bulk_in_unbound->Wait();
  driver_test().RunInEnvironmentTypeContext(
      [&](Environment& env) { EXPECT_GE(env.usb_fidl_server().bulk_in_ep().unbind_count(), 1u); });
}

TEST_F(UmsTest, ShortCswReturnsError) {
  StartDriver();

  std::unique_ptr<block_client::RemoteBlockDevice> client;
  ASSERT_NO_FATAL_FAILURE(ConnectLun(0, &client));

  driver_test().RunInEnvironmentTypeContext(
      [&](Environment& env) { env.context().truncate_next_csw_size = 5; });

  BlockFifoRequest request = {
      .command = {.opcode = BLOCK_OPCODE_FLUSH},
      .vmoid = BLOCK_VMOID_INVALID,
      .length = 0,
      .vmo_offset = 0,
      .dev_offset = 0,
  };

  EXPECT_STATUS(client->FifoTransaction(&request, 1), ZX_ERR_INTERNAL);

  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_EQ(env.context().reset_device_count, 1u);
    EXPECT_EQ(env.context().last_reset_device_index, 0u);
    EXPECT_EQ(env.context().cleared_endpoints, (std::vector<uint8_t>{kBulkInAddr, kBulkOutAddr}));
    EXPECT_EQ(env.context().reset_endpoints, (std::vector<uint8_t>{kBulkInAddr, kBulkOutAddr}));
  });
}

TEST_F(UmsTest, ShortDataChunkReturnsError) {
  StartDriver();

  std::unique_ptr<block_client::RemoteBlockDevice> client;
  ASSERT_NO_FATAL_FAILURE(ConnectLun(0, &client));

  fzl::VmoMapper mapper;
  zx::vmo vmo;
  ASSERT_OK(mapper.CreateAndMap(size_t{1024} * 1024, ZX_VM_PERM_READ, nullptr, &vmo));

  storage::Vmoid owned_vmoid;
  ASSERT_OK(client->BlockAttachVmo(vmo, &owned_vmoid));

  driver_test().RunInEnvironmentTypeContext(
      [&](Environment& env) { env.context().max_next_bulk_in_len = 512; });

  BlockFifoRequest request = {
      .command = {.opcode = BLOCK_OPCODE_READ},
      .vmoid = owned_vmoid.get(),
      .length = 65534,
      .vmo_offset = 0,
      .dev_offset = 0,
  };

  EXPECT_STATUS(client->FifoTransaction(&request, 1), ZX_ERR_IO);
  ASSERT_OK(client->BlockDetachVmo(std::move(owned_vmoid)));
}

TEST_F(UmsTest, LateCompletionAfterCancelAllFailure) {
  StartDriver();

  FakeUsbEndpoint* bulk_out_ep = nullptr;
  async_dispatcher_t* env_dispatcher = nullptr;
  driver_test().RunInEnvironmentTypeContext([&](Environment& env) {
    bulk_out_ep = &env.usb_fidl_server().bulk_out_ep();
    env_dispatcher = env.usb_fidl_server().dispatcher();
    bulk_out_ep->SetCancelAllStatus(ZX_ERR_IO_NOT_PRESENT);
  });

  std::atomic<size_t> in_flight_before_late_completion = 0;
  std::atomic<bool> late_completion_recycled = false;
  driver_test().RunInDriverContext([&](TestUsbMassStorageDevice& driver) {
    driver.set_after_infinite_wait([&] {
      // CancelAll() has failed and woken the waiter (clearing ep.active), while Stop() is still
      // waiting for WorkerLoop to exit so CloseEndpoints() has not run yet.
      in_flight_before_late_completion.store(driver.BulkOutInFlightCount());
      ASSERT_OK(async::PostTask(
          env_dispatcher, [bulk_out_ep] { bulk_out_ep->CompleteHeldRequests(ZX_ERR_CANCELED); }));
      while (driver.BulkOutInFlightCount() != 0) {
        zx::nanosleep(zx::deadline_after(zx::msec(1)));
      }
      late_completion_recycled.store(true);
    });
  });

  HeldFlushRequest held;
  ASSERT_NO_FATAL_FAILURE(StartHeldFlushOnBulkOut(&held));

  EXPECT_OK(driver_test().StopDriver());
  driver_stopped_ = true;

  held.Join();
  EXPECT_STATUS(held.status.load(), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(in_flight_before_late_completion.load(), 1u);
  EXPECT_TRUE(late_completion_recycled.load());
}

FUCHSIA_DRIVER_EXPORT2(TestUsbMassStorageDevice);

}  // namespace
