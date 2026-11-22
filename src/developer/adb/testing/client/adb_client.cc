// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/adb/testing/client/adb_client.h"

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <lib/component/incoming/cpp/directory.h>
#include <lib/component/incoming/cpp/service.h>
#include <lib/device-watcher/cpp/device-watcher.h>
#include <lib/syslog/cpp/macros.h>
#include <unistd.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <algorithm>
#include <filesystem>
#include <iostream>
#include <string>
#include <vector>

#include <usb/usb.h>

#include "src/developer/adb/third_party/adb/adb-protocol.h"
#include "src/developer/adb/third_party/adb/types.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

AdbClientImpl::AdbClientImpl(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

void AdbClientImpl::ResetPacketState() {
  remote_id_ = 0;
  payload_mode_ = PayloadMode::kNone;
  remaining_payload_bytes_ = 0;
}

void AdbClientImpl::ClearWritePool() {
  write_reqs_.emplace();
  write_vmos_.clear();
}

void AdbClientImpl::SetEndpointsForTesting(
    fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_in,
    fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_out, zx::vmo read_vmo,
    zx::vmo write_vmo) {
  ResetSessionState(ZX_ERR_CANCELED);
  read_request_pending_ = false;
  read_vmo_ = std::move(read_vmo);
  ClearWritePool();
  if (write_vmo.is_valid()) {
    write_vmos_.emplace(kFirstBulkWriteVmoId, std::move(write_vmo));
    usb::FidlRequest req(usb::EndpointType::BULK);
    req.add_vmo_id(kFirstBulkWriteVmoId);
    write_reqs_->Add(std::move(req));
  }
  bulk_in_.Bind(std::move(bulk_in), dispatcher_, this);
  bulk_out_.Bind(std::move(bulk_out), dispatcher_, &bulk_out_handler_);
  usb_connected_ = true;
}

void AdbClientImpl::Setup(AdbClientImpl::SetupCompleter::Sync& completer) {
  FX_LOGS(INFO) << "AdbClientImpl::Setup called.";
  ResetSessionState(ZX_ERR_CANCELED);
  usb_connected_ = false;
  bulk_in_ = {};
  bulk_out_ = {};
  bulk_in_addr_ = 0;
  bulk_out_addr_ = 0;
  read_request_pending_ = false;
  read_vmo_.reset();
  ClearWritePool();

  if (auto status = DiscoverAndConnect(); status != ZX_OK) {
    FX_LOGS(ERROR) << "DiscoverAndConnect failed: " << zx_status_get_string(status);
    completer.Reply(fit::error(status));
    return;
  }
  completer.Reply(fit::ok());
}

void AdbClientImpl::Connect(AdbClientImpl::ConnectCompleter::Sync& completer) {
  FX_LOGS(INFO) << "AdbClientImpl::Connect called.";
  if (!usb_connected_) {
    FX_LOGS(ERROR) << "USB not connected. Call Setup() first.";
    completer.Reply(fit::error(ZX_ERR_BAD_STATE));
    return;
  }
  if (connect_completer_ || execute_completer_) {
    completer.Reply(fit::error(ZX_ERR_SHOULD_WAIT));
    return;
  }

  handshake_complete_ = false;
  ResetPacketState();

  // Construct A_CNXN packet
  apacket* p = get_apacket();
  FX_LOGS(INFO) << "Sending A_CNXN packet";
  p->msg.command = A_CNXN;
  p->msg.arg0 = A_VERSION;
  p->msg.arg1 = MAX_PAYLOAD;
  const char* payload = "host::\0";
  size_t len = strlen(payload) + 1;
  p->msg.data_length = static_cast<uint32_t>(len);
  p->payload.resize(len);
  memcpy(p->payload.data(), payload, len);
  p->msg.data_check = calculate_apacket_checksum(p);
  p->msg.magic = p->msg.command ^ 0xffffffff;

  if (auto status = SendPacket(p); status != ZX_OK) {
    FX_LOGS(ERROR) << "SendPacket failed: " << zx_status_get_string(status);
    put_apacket(p);
    completer.Reply(fit::error(status));
    return;
  }
  put_apacket(p);

  // Save the completer and wait for the response.
  connect_completer_ = completer.ToAsync();

  // Queue a read request for the handshake response.
  if (auto status = QueueReadRequest(); status != ZX_OK) {
    FX_LOGS(ERROR) << "Failed to queue read request: " << zx_status_get_string(status);
    connect_completer_->Reply(fit::error(status));
    connect_completer_.reset();
  }
}

void AdbClientImpl::ExecuteCommand(AdbClientImpl::ExecuteCommandRequest& request,
                                   AdbClientImpl::ExecuteCommandCompleter::Sync& completer) {
  FX_LOGS(INFO) << "AdbClientImpl::ExecuteCommand called with " << request.command();
  if (!usb_connected_ || !handshake_complete_) {
    completer.Reply(fit::error(ZX_ERR_BAD_STATE));
    return;
  }
  // TODO(puneetha): Support multiple simultaneous commands.
  if (execute_completer_) {
    completer.Reply(fit::error(ZX_ERR_SHOULD_WAIT));
    return;
  }
  execute_completer_ = completer.ToAsync();
  command_output_.clear();

  // Open a shell stream for the command.
  // Use a new local ID for each command session.
  local_id_++;
  remote_id_ = 0;
  if (payload_mode_ == PayloadMode::kWrite) {
    payload_mode_ = PayloadMode::kNone;
    remaining_payload_bytes_ = 0;
  }
  std::string cmd = "shell:" + std::string(request.command());

  apacket* p = get_apacket();
  p->msg.command = A_OPEN;
  p->msg.arg0 = local_id_;
  p->msg.arg1 = 0;
  p->msg.data_length = static_cast<uint32_t>(cmd.length() + 1);
  p->payload.resize(p->msg.data_length);
  memcpy(p->payload.data(), cmd.c_str(), cmd.length());
  p->payload[cmd.length()] = '\0';
  p->msg.data_check = calculate_apacket_checksum(p);
  p->msg.magic = p->msg.command ^ 0xffffffff;

  // Ensure we are listening for the response BEFORE we send the request.
  if (auto status = QueueReadRequest(); status != ZX_OK) {
    FX_LOGS(ERROR) << "Failed to queue read request: " << zx_status_get_string(status);
    execute_completer_->Reply(fit::error(status));
    execute_completer_.reset();
    put_apacket(p);
    return;
  }

  if (auto status = SendPacket(p); status != ZX_OK) {
    execute_completer_->Reply(fit::error(status));
    execute_completer_.reset();
    put_apacket(p);
    return;
  }
  put_apacket(p);
}

void AdbClientImpl::handle_unknown_method(
    fidl::UnknownMethodMetadata<fuchsia_testing_adb::Client> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {
  FX_LOGS(WARNING) << "Unknown method called: " << metadata.method_ordinal;
}

void AdbClientImpl::OnCompletion(
    fidl::Event<fuchsia_hardware_usb_endpoint::Endpoint::OnCompletion>& event) {
  for (auto& completion : event.completion()) {
    read_request_pending_ = false;

    zx_status_t status = completion.status().value_or(ZX_ERR_IO);
    if (status != ZX_OK) {
      FX_LOGS(ERROR) << "Bulk IN completion error: " << zx_status_get_string(status);
      if (status == ZX_ERR_IO_NOT_PRESENT) {
        usb_connected_ = false;
      }
      ResetSessionState(status);
      return;
    }

    if (!completion.request().has_value() || !completion.request()->data().has_value() ||
        completion.request()->data()->empty()) {
      ResetSessionState(ZX_ERR_IO);
      return;
    }

    auto& region = (*completion.request()->data())[0];
    if (!region.buffer().has_value() || !region.buffer()->vmo_id().has_value()) {
      ResetSessionState(ZX_ERR_IO);
      return;
    }

    size_t len = static_cast<size_t>(completion.transfer_size().value_or(0));
    uint64_t offset = region.offset().value_or(0);
    if (len > kBulkReadSize || offset > kBulkReadSize - len) {
      FX_LOGS(ERROR) << "VMO transfer out of bounds: offset=" << offset << " len=" << len;
      ResetSessionState(ZX_ERR_IO);
      return;
    }
    std::vector<uint8_t> vmo_buf(len);
    if (len > 0) {
      if (auto cache_status =
              read_vmo_.op_range(ZX_VMO_OP_CACHE_CLEAN_INVALIDATE, offset, len, nullptr, 0);
          cache_status != ZX_OK) {
        FX_LOGS(ERROR) << "Failed to invalidate VMO cache: " << zx_status_get_string(cache_status);
        ResetSessionState(cache_status);
        return;
      }
      if (auto read_status = read_vmo_.read(vmo_buf.data(), offset, len); read_status != ZX_OK) {
        FX_LOGS(ERROR) << "Failed to read from VMO: " << zx_status_get_string(read_status);
        ResetSessionState(read_status);
        return;
      }
    }
    const uint8_t* data = vmo_buf.data();

    size_t buf_offset = 0;
    while (buf_offset < len) {
      const uint8_t* cur_data = data + buf_offset;
      size_t rem_len = len - buf_offset;

      if (remaining_payload_bytes_ > 0) {
        size_t to_consume = std::min(rem_len, remaining_payload_bytes_);
        const PayloadMode mode = payload_mode_;
        if (mode == PayloadMode::kWrite) {
          command_output_.append(reinterpret_cast<const char*>(cur_data), to_consume);
        }
        remaining_payload_bytes_ -= to_consume;
        buf_offset += to_consume;

        if (remaining_payload_bytes_ == 0) {
          payload_mode_ = PayloadMode::kNone;
          if (mode == PayloadMode::kConnect) {
            handshake_complete_ = true;
            if (connect_completer_) {
              connect_completer_->Reply(fit::ok());
              connect_completer_.reset();
            }
          } else if (mode == PayloadMode::kWrite) {
            if (zx_status_t ack_status = SendOkay(); ack_status != ZX_OK) {
              FX_LOGS(ERROR) << "Failed to send A_OKAY: " << zx_status_get_string(ack_status);
              ResetSessionState(ack_status);
              return;
            }
          }
        }
        continue;
      }

      if (rem_len < sizeof(amessage)) {
        FX_LOGS(ERROR) << "Received packet too small for ADB header: " << rem_len;
        ResetSessionState(ZX_ERR_IO);
        return;
      }

      amessage msg;
      memcpy(&msg, cur_data, sizeof(amessage));
      buf_offset += sizeof(amessage);

      if (msg.magic != (msg.command ^ 0xffffffffu) || msg.data_length > MAX_PAYLOAD) {
        FX_LOGS(ERROR) << "Received invalid ADB packet header: cmd=0x" << std::hex << msg.command
                       << " magic=0x" << msg.magic << " len=" << std::dec << msg.data_length;
        ResetSessionState(ZX_ERR_IO);
        return;
      }

      FX_LOGS(INFO) << "Received ADB packet: cmd=0x" << std::hex << msg.command << " arg0=0x"
                    << msg.arg0 << " arg1=0x" << msg.arg1 << " len=" << std::dec << msg.data_length;

      size_t available_after_header = rem_len - sizeof(amessage);
      size_t payload_in_packet =
          std::min(available_after_header, static_cast<size_t>(msg.data_length));
      size_t remaining_payload =
          (msg.data_length > payload_in_packet) ? (msg.data_length - payload_in_packet) : 0;

      if (msg.command == A_CNXN) {
        FX_LOGS(INFO) << "Received A_CNXN response";
        buf_offset += payload_in_packet;
        if (remaining_payload > 0) {
          payload_mode_ = PayloadMode::kConnect;
          remaining_payload_bytes_ = remaining_payload;
        } else {
          handshake_complete_ = true;
          if (connect_completer_) {
            connect_completer_->Reply(fit::ok());
            connect_completer_.reset();
          }
        }
      } else if (msg.command == A_AUTH) {
        FX_LOGS(INFO) << "Received A_AUTH response - auth not supported yet";
        buf_offset += payload_in_packet;
        if (remaining_payload > 0) {
          payload_mode_ = PayloadMode::kDiscard;
          remaining_payload_bytes_ = remaining_payload;
        }
        if (connect_completer_) {
          connect_completer_->Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
          connect_completer_.reset();
        }
      } else if (msg.command == A_OKAY) {
        buf_offset += payload_in_packet;
        if (remaining_payload > 0) {
          payload_mode_ = PayloadMode::kDiscard;
          remaining_payload_bytes_ = remaining_payload;
        }
        if (msg.arg1 == local_id_) {
          if (remote_id_ == 0) {
            remote_id_ = msg.arg0;
            FX_LOGS(INFO) << "ADB Stream opened (local=" << local_id_ << ", remote=" << remote_id_
                          << ")";
          } else {
            FX_LOGS(INFO) << "ADB Device acknowledged write (local=" << local_id_ << ")";
          }
        }
      } else if (msg.command == A_WRTE) {
        if (execute_completer_ && msg.arg1 == local_id_ &&
            (remote_id_ == 0 || msg.arg0 == remote_id_)) {
          if (remote_id_ == 0) {
            remote_id_ = msg.arg0;
          }
          if (payload_in_packet > 0) {
            command_output_.append(reinterpret_cast<const char*>(cur_data + sizeof(amessage)),
                                   payload_in_packet);
          }
          buf_offset += payload_in_packet;
          if (remaining_payload > 0) {
            payload_mode_ = PayloadMode::kWrite;
            remaining_payload_bytes_ = remaining_payload;
          } else if (zx_status_t ack_status = SendOkay(); ack_status != ZX_OK) {
            FX_LOGS(ERROR) << "Failed to send A_OKAY: " << zx_status_get_string(ack_status);
            ResetSessionState(ack_status);
            return;
          }
        } else {
          buf_offset += payload_in_packet;
          if (remaining_payload > 0) {
            payload_mode_ = PayloadMode::kDiscard;
            remaining_payload_bytes_ = remaining_payload;
          }
        }
      } else if (msg.command == A_CLSE) {
        buf_offset += payload_in_packet;
        if (remaining_payload > 0) {
          payload_mode_ = PayloadMode::kDiscard;
          remaining_payload_bytes_ = remaining_payload;
        }
        if (execute_completer_ && msg.arg1 == local_id_ &&
            (remote_id_ == 0 || msg.arg0 == remote_id_)) {
          FX_LOGS(INFO) << "ADB Stream closed. Output size: " << command_output_.length();
          execute_completer_->Reply(fit::ok(std::move(command_output_)));
          command_output_.clear();
          execute_completer_.reset();
        }
      } else {
        FX_LOGS(INFO) << "Received unexpected command: " << std::hex << msg.command;
        buf_offset += payload_in_packet;
        if (remaining_payload > 0) {
          payload_mode_ = PayloadMode::kDiscard;
          remaining_payload_bytes_ = remaining_payload;
        }
      }
    }
  }

  // Keep a read request queued on the bulk IN pipe while connected.
  if (usb_connected_) {
    if (auto status = QueueReadRequest(); status != ZX_OK) {
      FX_LOGS(ERROR) << "Failed to re-queue read request: " << zx_status_get_string(status);
      ResetSessionState(status);
      return;
    }
  }
}

void AdbClientImpl::ResetSessionState(zx_status_t status) {
  handshake_complete_ = false;
  command_output_.clear();
  ResetPacketState();
  if (connect_completer_) {
    connect_completer_->Reply(fit::error(status));
    connect_completer_.reset();
  }
  if (execute_completer_) {
    execute_completer_->Reply(fit::error(status));
    execute_completer_.reset();
  }
}

void AdbClientImpl::BulkOutEventHandler::OnCompletion(
    fidl::Event<fuchsia_hardware_usb_endpoint::Endpoint::OnCompletion>& event) {
  for (auto& completion : event.completion()) {
    if (completion.request().has_value()) {
      parent_->write_reqs_->Put(usb::FidlRequest(std::move(*completion.request())));
    }
  }
  for (const auto& completion : event.completion()) {
    zx_status_t status = completion.status().value_or(ZX_ERR_IO);
    if (status != ZX_OK) {
      FX_LOGS(ERROR) << "Bulk OUT completion error: " << zx_status_get_string(status);
      if (status == ZX_ERR_IO_NOT_PRESENT) {
        parent_->usb_connected_ = false;
      }
      parent_->ResetSessionState(status);
      return;
    }
  }
}

void AdbClientImpl::BulkOutEventHandler::on_fidl_error(fidl::UnbindInfo error) {
  parent_->on_fidl_error(error);
}

void AdbClientImpl::on_fidl_error(fidl::UnbindInfo error) {
  FX_LOGS(ERROR) << "Bulk endpoint FIDL error: " << error;
  usb_connected_ = false;
  bulk_in_ = {};
  bulk_out_ = {};
  read_request_pending_ = false;
  read_vmo_.reset();
  ClearWritePool();
  ResetSessionState(error.status());
}

zx_status_t AdbClientImpl::DiscoverAndConnect() {
  FX_LOGS(INFO) << "Discovering ADB devices...";

  // Log all available services for debugging
  for (const char* svc_name :
       {fuchsia_hardware_usb_device::Service::Name, fuchsia_hardware_usb::UsbService::Name}) {
    std::string path = std::string("/svc/") + svc_name;
    if (std::filesystem::exists(path)) {
      FX_LOGS(INFO) << "Instances in " << path << ":";
      for (const auto& entry : std::filesystem::directory_iterator(path)) {
        FX_LOGS(INFO) << "  " << entry.path().filename().string();
      }
    } else {
      FX_LOGS(INFO) << path << " does not exist";
    }
  }

  // Discover devices via ServiceFS
  auto base_svc_dir = component::OpenDirectory("/svc");
  if (base_svc_dir.is_error()) {
    FX_LOGS(ERROR) << "Failed to open /svc: " << base_svc_dir.status_string();
    return base_svc_dir.status_value();
  }

  std::string service_path = fuchsia_hardware_usb_device::Service::Name;
  FX_LOGS(INFO) << "Watching for devices in /svc/" << service_path;

  auto watcher_dir = component::OpenDirectoryAt(base_svc_dir->borrow(), service_path);
  if (watcher_dir.is_ok()) {
    auto result = device_watcher::WatchDirectoryForItems<zx_status_t>(
        watcher_dir->borrow(),
        [this, &base_svc_dir](std::string_view instance) -> std::optional<zx_status_t> {
          if (instance == "." || instance == "..") {
            return std::nullopt;
          }

          FX_LOGS(INFO) << "Trying service instance: " << instance;
          auto open_result = component::OpenServiceAt<fuchsia_hardware_usb_device::Service>(
              base_svc_dir->borrow(), instance);
          if (open_result.is_error()) {
            return std::nullopt;
          }

          auto connect_result = open_result->connect_device();
          if (connect_result.is_error()) {
            return std::nullopt;
          }

          fidl::SyncClient device{std::move(connect_result.value())};
          if (auto status = ProcessDevice(device); status == ZX_OK) {
            FX_LOGS(INFO) << "Found ADB device via service: " << instance;
            return ZX_OK;
          }
          return std::nullopt;
        });

    if (result.is_ok()) {
      return ZX_OK;
    }
    FX_LOGS(ERROR) << "Failed to discover ADB device via service: " << result.error_value();
  }

  return ZX_ERR_NOT_FOUND;
}

zx_status_t AdbClientImpl::ProcessDevice(
    fidl::SyncClient<fuchsia_hardware_usb_device::Device>& device) {
  auto desc_result = device->GetDeviceDescriptor();
  if (desc_result.is_error()) {
    FX_LOGS(ERROR) << "GetDeviceDescriptor failed: " << desc_result.error_value().status();
    return desc_result.error_value().status();
  }

  auto config_result = device->GetConfiguration();
  if (config_result.is_error()) {
    FX_LOGS(ERROR) << "GetConfiguration failed: " << config_result.error_value().status();
    return config_result.error_value().status();
  }

  FX_LOGS(INFO) << "Active config: " << static_cast<uint32_t>(config_result->configuration());

  fuchsia_hardware_usb_device::DeviceGetConfigurationDescriptorRequest full_desc_req;
  full_desc_req.config(config_result->configuration());

  auto full_desc_result = device->GetConfigurationDescriptor(full_desc_req);
  if (full_desc_result.is_error()) {
    FX_LOGS(ERROR) << "GetConfigurationDescriptor failed: "
                   << full_desc_result.error_value().status();
    return full_desc_result.error_value().status();
  }
  if (full_desc_result->s() != ZX_OK) {
    FX_LOGS(ERROR) << "GetConfigurationDescriptor status error: " << full_desc_result->s();
    return full_desc_result->s();
  }

  FX_LOGS(INFO) << "Searching for ADB interface in descriptors";
  return FindAdbInterface(full_desc_result->desc().data(), full_desc_result->desc().size());
}

zx_status_t AdbClientImpl::FindAdbInterface(const uint8_t* data, size_t len) {
  usb_desc_iter_t iter;
  if (usb_desc_iter_init_unowned(const_cast<uint8_t*>(data), len, &iter) != ZX_OK) {
    return ZX_ERR_INTERNAL;
  }

  usb_interface_descriptor_t* intf = nullptr;
  while ((intf = usb_desc_iter_next_interface(&iter, true)) != nullptr) {
    // ADB interface: Class 0xFF (Vendor Specific), Subclass 0x42, Protocol 0x01
    if (intf->b_interface_class == 0xFF && intf->b_interface_sub_class == 0x42 &&
        intf->b_interface_protocol == 0x01) {
      FX_LOGS(INFO) << "Found ADB interface";
      bulk_in_addr_ = 0;
      bulk_out_addr_ = 0;
      usb_endpoint_descriptor_t* ep = nullptr;
      while ((ep = usb_desc_iter_next_endpoint(&iter)) != nullptr) {
        if (usb_ep_type(ep) == fdescriptor::EndpointType::kBulk) {
          if (usb_ep_direction(ep) == fdescriptor::EndpointDirection::kIn) {
            bulk_in_addr_ = ep->b_endpoint_address;
          } else {
            bulk_out_addr_ = ep->b_endpoint_address;
          }
        }
      }
      if (bulk_in_addr_ && bulk_out_addr_) {
        FX_LOGS(INFO) << "Found ADB bulk endpoints: IN 0x" << std::hex
                      << static_cast<uint32_t>(bulk_in_addr_) << ", OUT 0x"
                      << static_cast<uint32_t>(bulk_out_addr_);
        return ConnectEndpoints();
      }
    }
  }
  return ZX_ERR_NOT_FOUND;
}

zx_status_t AdbClientImpl::ConnectEndpoints() {
  FX_LOGS(INFO) << "Connecting to ADB bulk endpoints";
  auto base_svc_dir = component::OpenDirectory("/svc");
  if (base_svc_dir.is_error()) {
    FX_LOGS(ERROR) << "Failed to open /svc: " << base_svc_dir.status_string();
    return base_svc_dir.status_value();
  }

  std::string svc_name = fuchsia_hardware_usb::UsbService::Name;
  auto watcher_dir = component::OpenDirectoryAt(base_svc_dir->borrow(), svc_name);
  if (watcher_dir.is_error()) {
    FX_LOGS(ERROR) << "Failed to open /svc/" << svc_name << ": " << watcher_dir.status_string();
    return watcher_dir.status_value();
  }

  // Watch /svc/fuchsia.hardware.usb.UsbService for the usb-composite interface node instance.
  // We expect at least two instances:
  // 1. One from the usb-bus (parent device). This will likely fail to connect to
  //    endpoints because the usb-composite driver has already bound to it and
  //    claimed the device.
  // 2. One from usb-composite (interface node). This is the one we want to connect
  //    to, as it provides access to the scoped ADB interface endpoints.
  auto result = device_watcher::WatchDirectoryForItems<zx_status_t>(
      watcher_dir->borrow(),
      [this, &base_svc_dir](std::string_view try_instance) -> std::optional<zx_status_t> {
        if (try_instance == "." || try_instance == "..") {
          return std::nullopt;
        }

        FX_LOGS(INFO) << "Attempting to connect to UsbService instance: " << try_instance;
        auto open_result = component::OpenServiceAt<fuchsia_hardware_usb::UsbService>(
            base_svc_dir->borrow(), try_instance);
        if (open_result.is_error()) {
          return std::nullopt;
        }

        auto connect_result = open_result->connect_device();
        if (connect_result.is_error()) {
          return std::nullopt;
        }

        fidl::SyncClient usb{std::move(connect_result.value())};

        auto in_endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
        if (in_endpoints.is_error()) {
          return std::nullopt;
        }
        auto out_endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
        if (out_endpoints.is_error()) {
          return std::nullopt;
        }

        fuchsia_hardware_usb::UsbConnectToEndpointRequest in_req;
        in_req.ep_addr(bulk_in_addr_);
        in_req.ep(std::move(in_endpoints->server));

        auto in_res = usb->ConnectToEndpoint(std::move(in_req));
        if (in_res.is_error()) {
          FX_LOGS(WARNING) << "ConnectToEndpoint (IN) failed for " << try_instance << ": "
                           << in_res.error_value().FormatDescription();
          return std::nullopt;
        }

        fuchsia_hardware_usb::UsbConnectToEndpointRequest out_req;
        out_req.ep_addr(bulk_out_addr_);
        out_req.ep(std::move(out_endpoints->server));

        auto out_res = usb->ConnectToEndpoint(std::move(out_req));
        if (out_res.is_error()) {
          FX_LOGS(WARNING) << "ConnectToEndpoint (OUT) failed for " << try_instance << ": "
                           << out_res.error_value().FormatDescription();
          return std::nullopt;
        }

        fidl::Arena arena;
        auto vmo_info = fuchsia_hardware_usb_endpoint::wire::VmoInfo::Builder(arena)
                            .id(kBulkReadVmoId)
                            .size(kBulkReadSize)
                            .Build();
        auto vmo_res =
            fidl::WireCall(in_endpoints->client)
                ->RegisterVmos(
                    fidl::VectorView<fuchsia_hardware_usb_endpoint::wire::VmoInfo>::FromExternal(
                        &vmo_info, 1));
        if (!vmo_res.ok() || vmo_res->vmos.empty() || !vmo_res->vmos[0].has_vmo()) {
          FX_LOGS(WARNING) << "RegisterVmos failed for " << try_instance;
          return std::nullopt;
        }
        read_vmo_ = std::move(vmo_res->vmos[0].vmo());

        fidl::VectorView<fuchsia_hardware_usb_endpoint::wire::VmoInfo> out_vmo_infos(
            arena, kBulkWriteVmoCount);
        for (size_t i = 0; i < kBulkWriteVmoCount; ++i) {
          out_vmo_infos[i] = fuchsia_hardware_usb_endpoint::wire::VmoInfo::Builder(arena)
                                 .id(kFirstBulkWriteVmoId + i)
                                 .size(kBulkWriteSize)
                                 .Build();
        }
        auto out_vmo_res = fidl::WireCall(out_endpoints->client)->RegisterVmos(out_vmo_infos);
        if (!out_vmo_res.ok() || out_vmo_res->vmos.size() != kBulkWriteVmoCount) {
          FX_LOGS(WARNING) << "Bulk OUT RegisterVmos failed for " << try_instance;
          return std::nullopt;
        }
        ClearWritePool();
        for (auto& vmo_handle : out_vmo_res->vmos) {
          if (!vmo_handle.has_vmo() || !vmo_handle.has_id()) {
            FX_LOGS(WARNING) << "Invalid bulk OUT VmoHandle for " << try_instance;
            ClearWritePool();
            return std::nullopt;
          }
          write_vmos_.emplace(vmo_handle.id(), std::move(vmo_handle.vmo()));
          usb::FidlRequest req(usb::EndpointType::BULK);
          req.add_vmo_id(vmo_handle.id());
          write_reqs_->Add(std::move(req));
        }

        bulk_in_.Bind(std::move(in_endpoints->client), dispatcher_, this);
        bulk_out_.Bind(std::move(out_endpoints->client), dispatcher_, &bulk_out_handler_);

        FX_LOGS(INFO) << "Successfully bound ADB endpoints using instance: " << try_instance;
        usb_connected_ = true;
        return ZX_OK;
      });

  if (result.is_ok()) {
    return ZX_OK;
  }

  FX_LOGS(ERROR) << "Failed to connect to any UsbService instance for ADB endpoints: "
                 << result.error_value();
  return ZX_ERR_NOT_FOUND;
}

zx_status_t AdbClientImpl::SendOkay() {
  apacket* ack = get_apacket();
  ack->msg.command = A_OKAY;
  ack->msg.arg0 = local_id_;
  ack->msg.arg1 = remote_id_;
  ack->msg.magic = ack->msg.command ^ 0xffffffff;
  zx_status_t status = SendPacket(ack);
  put_apacket(ack);
  return status;
}

zx_status_t AdbClientImpl::SendPacket(apacket* p) {
  if (!usb_connected_ || !bulk_out_.is_valid()) {
    return ZX_ERR_BAD_STATE;
  }

  size_t data_len = sizeof(amessage) + p->msg.data_length;
  if (data_len > kBulkWriteSize) {
    FX_LOGS(ERROR) << "Packet too large for bulk OUT buffer: " << data_len;
    return ZX_ERR_BUFFER_TOO_SMALL;
  }

  auto req = write_reqs_->Get();
  if (!req.has_value()) {
    FX_LOGS(ERROR) << "No free bulk OUT requests available";
    return ZX_ERR_SHOULD_WAIT;
  }

  const uint64_t vmo_id = (*req)->data()->at(0).buffer()->vmo_id().value();
  auto vmo_it = write_vmos_.find(vmo_id);
  if (vmo_it == write_vmos_.end()) {
    FX_LOGS(ERROR) << "Missing VMO for bulk OUT vmo_id=" << vmo_id;
    write_reqs_->Put(std::move(*req));
    return ZX_ERR_INTERNAL;
  }

  std::vector<uint8_t> data(data_len);
  memcpy(data.data(), &p->msg, sizeof(amessage));
  if (p->msg.data_length > 0) {
    memcpy(data.data() + sizeof(amessage), p->payload.data(), p->msg.data_length);
  }
  if (zx_status_t write_status = vmo_it->second.write(data.data(), 0, data_len);
      write_status != ZX_OK) {
    FX_LOGS(ERROR) << "Failed to write bulk OUT VMO: " << zx_status_get_string(write_status);
    write_reqs_->Put(std::move(*req));
    return write_status;
  }
  if (zx_status_t cache_status =
          vmo_it->second.op_range(ZX_VMO_OP_CACHE_CLEAN, 0, data_len, nullptr, 0);
      cache_status != ZX_OK) {
    FX_LOGS(ERROR) << "Failed to clean bulk OUT VMO cache: " << zx_status_get_string(cache_status);
    write_reqs_->Put(std::move(*req));
    return cache_status;
  }

  (*req)->data()->at(0).offset(0).size(data_len);
  (*req)->defer_completion(false);

  std::vector<fuchsia_hardware_usb_request::Request> requests;
  requests.emplace_back(req->take_request());

  fuchsia_hardware_usb_endpoint::EndpointQueueRequestsRequest queue_request;
  queue_request.req(std::move(requests));

  auto result = bulk_out_->QueueRequests(std::move(queue_request));
  if (result.is_error()) {
    usb::FidlRequest recycle(usb::EndpointType::BULK);
    recycle.add_vmo_id(vmo_id);
    write_reqs_->Put(std::move(recycle));
    FX_LOGS(ERROR) << "Failed to queue write request: " << result.error_value();
    return result.error_value().status();
  }
  return ZX_OK;
}

zx_status_t AdbClientImpl::QueueReadRequest() {
  if (!usb_connected_ || !bulk_in_.is_valid()) {
    FX_LOGS(ERROR) << "Bulk IN endpoint is not connected";
    return ZX_ERR_BAD_STATE;
  }
  if (read_request_pending_) {
    return ZX_OK;
  }

  // A bulk IN read completes once the buffer is full or the device ends the transfer with a short
  // packet. While a payload is in flight, request only the remaining payload bytes (up to
  // kBulkReadSize) so packet-aligned payloads complete without requiring a zero-length packet.
  const size_t read_size = remaining_payload_bytes_ > 0
                               ? std::min(remaining_payload_bytes_, kBulkReadSize)
                               : kBulkReadSize;

  fuchsia_hardware_usb_request::Request req;
  req.data().emplace();
  fuchsia_hardware_usb_request::BufferRegion region;
  region.buffer(fuchsia_hardware_usb_request::Buffer::WithVmoId(kBulkReadVmoId));
  region.offset(0);
  region.size(read_size);
  req.data()->emplace_back(std::move(region));
  req.defer_completion(false);
  req.information(fuchsia_hardware_usb_request::RequestInfo::WithBulk({}));

  std::vector<fuchsia_hardware_usb_request::Request> requests;
  requests.emplace_back(std::move(req));

  fuchsia_hardware_usb_endpoint::EndpointQueueRequestsRequest queue_request;
  queue_request.req(std::move(requests));

  auto result = bulk_in_->QueueRequests(std::move(queue_request));
  if (result.is_error()) {
    FX_LOGS(ERROR) << "Failed to queue read request: " << result.error_value();
    return result.error_value().status();
  }
  read_request_pending_ = true;
  return ZX_OK;
}
