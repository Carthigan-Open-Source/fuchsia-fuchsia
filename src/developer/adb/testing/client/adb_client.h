// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_ADB_TESTING_CLIENT_ADB_CLIENT_H_
#define SRC_DEVELOPER_ADB_TESTING_CLIENT_ADB_CLIENT_H_

#include <fidl/fuchsia.hardware.usb.device/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fidl/fuchsia.testing.adb/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/fit/function.h>
#include <lib/zx/result.h>
#include <lib/zx/vmo.h>

#include <array>
#include <cstddef>
#include <cstdint>
#include <deque>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <unordered_map>
#include <vector>

#include <usb/request-fidl.h>

#include "src/developer/adb/third_party/adb/adb-protocol.h"

class AdbClientImpl : public fidl::Server<fuchsia_testing_adb::Client>,
                      public fidl::AsyncEventHandler<fuchsia_hardware_usb_endpoint::Endpoint> {
 public:
  explicit AdbClientImpl(async_dispatcher_t* dispatcher);

  void Setup(SetupCompleter::Sync& completer) override;
  void Connect(ConnectCompleter::Sync& completer) override;
  void ExecuteCommand(ExecuteCommandRequest& request,
                      ExecuteCommandCompleter::Sync& completer) override;
  void RunService(RunServiceRequest& request, RunServiceCompleter::Sync& completer) override;
  void OpenStreamAndStopReading(OpenStreamAndStopReadingRequest& request,
                                OpenStreamAndStopReadingCompleter::Sync& completer) override;
  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_testing_adb::Client> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override;

  void OnCompletion(
      fidl::Event<fuchsia_hardware_usb_endpoint::Endpoint::OnCompletion>& event) override;
  void on_fidl_error(fidl::UnbindInfo error) override;

  // Maximum bytes buffered for a FIDL reply (Connect banner, ExecuteCommand, or RunService output),
  // leaving headroom for the FIDL transactional header and result envelope within 64 KiB.
  static constexpr size_t kMaxReplyPayloadBytes = ZX_CHANNEL_MAX_MSG_BYTES - 1024;

  struct AdbBulkEndpoints {
    uint8_t bulk_in = 0;
    uint8_t bulk_out = 0;
  };
  static zx::result<AdbBulkEndpoints> ParseAdbBulkEndpoints(std::span<const uint8_t> descriptors);

  // Binds endpoint channels and the bulk IN/OUT VMOs directly for unit testing. Each of
  // |write_vmos| backs one bulk OUT request, and its key is the VMO ID the request refers to.
  void SetEndpointsForTesting(fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_in,
                              fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_out,
                              zx::vmo read_vmo, std::unordered_map<uint64_t, zx::vmo> write_vmos);
  void UnbindBulkOutForTesting() { bulk_out_ = {}; }

 private:
  using StreamCallback = fit::callback<void(zx::result<std::string>)>;

  class BulkOutEventHandler
      : public fidl::AsyncEventHandler<fuchsia_hardware_usb_endpoint::Endpoint> {
   public:
    explicit BulkOutEventHandler(AdbClientImpl* parent) : parent_(parent) {}

    void OnCompletion(
        fidl::Event<fuchsia_hardware_usb_endpoint::Endpoint::OnCompletion>& event) override;
    void on_fidl_error(fidl::UnbindInfo error) override;

   private:
    AdbClientImpl* parent_;
  };

  class UsbEventHandler : public fidl::AsyncEventHandler<fuchsia_hardware_usb::Usb> {
   public:
    explicit UsbEventHandler(AdbClientImpl* parent) : parent_(parent) {}

    void on_fidl_error(fidl::UnbindInfo error) override;
    void handle_unknown_event(
        fidl::UnknownEventMetadata<fuchsia_hardware_usb::Usb> metadata) override {}

   private:
    AdbClientImpl* parent_;
  };

  static constexpr uint64_t kBulkReadVmoId = 1;
  static constexpr size_t kBulkReadSize = 16384;
  static constexpr uint64_t kFirstBulkWriteVmoId = 1;
  // Each packet takes up to two bulk OUT requests: one for its header and one for its payload.
  static constexpr size_t kBulkWriteVmoCount = 8;
  static constexpr size_t kBulkWriteSize = 16384;

  enum class PayloadMode : uint8_t {
    kNone,
    kConnect,
    kAuth,
    kWrite,
    kDiscard,
  };

  void ResetPacketState();
  void ClearWritePool();
  zx_status_t DiscoverAndConnect();
  zx_status_t ProcessDevice(fidl::SyncClient<fuchsia_hardware_usb_device::Device>& device);
  zx_status_t ConnectEndpoints(const AdbBulkEndpoints& endpoints);
  zx_status_t SendPacket(apacket* p);
  // Copies |data| into the VMO of the bulk OUT request |req| and sets |req| up to send it.
  zx_status_t FillWriteRequest(usb::FidlRequest& req, std::span<const uint8_t> data);
  zx_status_t SendOkay();
  zx_status_t QueueReadRequest();
  void ResetSessionState(zx_status_t status);
  bool CompleteConnect();
  void AppendBanner(const uint8_t* data, size_t len);
  void AppendCommandOutput(const uint8_t* data, size_t len);

  // Opens a stream to |destination|, writes |input| to it, and calls |done| with everything the
  // device writes back once the device closes the stream. If |stop_reading_at_first_write| is set,
  // the client instead stops reading as soon as the device starts writing to the stream (see
  // OpenStreamAndStopReading()) and calls |done| with an empty string.
  void OpenStream(std::string_view destination, std::span<const uint8_t> input, StreamCallback done,
                  bool stop_reading_at_first_write = false);
  // Sends the next chunk of |pending_writes_| if the device acknowledged the previous one.
  zx_status_t SendNextWrite();
  void CompleteStream(zx::result<std::string> result);

  async_dispatcher_t* dispatcher_;
  bool usb_connected_ = false;
  bool handshake_complete_ = false;
  std::optional<ConnectCompleter::Async> connect_completer_;
  BulkOutEventHandler bulk_out_handler_{this};
  UsbEventHandler usb_handler_{this};
  // Kept bound so device teardown on USB disconnect closes the channel even if no bulk transfer is
  // in flight on usb-virtual-bus.
  fidl::Client<fuchsia_hardware_usb::Usb> usb_;
  fidl::Client<fuchsia_hardware_usb_endpoint::Endpoint> bulk_in_;
  fidl::Client<fuchsia_hardware_usb_endpoint::Endpoint> bulk_out_;

  StreamCallback stream_done_;
  // Whether to stop reading once the device starts writing to the open stream.
  bool stop_reading_at_first_write_ = false;
  std::string command_output_;
  bool command_output_overflow_ = false;
  // Data still to be written to the open stream, split into packets.
  std::deque<std::vector<uint8_t>> pending_writes_;
  // Whether a WRTE was sent and the device has not acknowledged it with OKAY yet.
  bool write_in_flight_ = false;
  // Maximum payload size the device accepts, from its A_CNXN.
  size_t max_payload_ = MAX_PAYLOAD_V1;
  // Connection banner received in the device's A_CNXN payload.
  std::string banner_;
  bool banner_overflow_ = false;
  // Partial ADB header bytes accumulated across short transfers.
  std::array<uint8_t, sizeof(amessage)> header_bytes_{};
  size_t header_bytes_len_ = 0;
  uint32_t local_id_ = 1;
  uint32_t remote_id_ = 0;
  PayloadMode payload_mode_ = PayloadMode::kNone;
  size_t remaining_payload_bytes_ = 0;
  bool read_request_pending_ = false;
  zx::vmo read_vmo_;
  std::optional<usb::FidlRequestPool> write_reqs_{std::in_place};
  std::unordered_map<uint64_t, zx::vmo> write_vmos_;
};

#endif  // SRC_DEVELOPER_ADB_TESTING_CLIENT_ADB_CLIENT_H_
