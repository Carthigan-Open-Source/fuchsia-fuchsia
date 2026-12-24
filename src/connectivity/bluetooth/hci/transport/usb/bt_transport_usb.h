// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CONNECTIVITY_BLUETOOTH_HCI_TRANSPORT_USB_BT_TRANSPORT_USB_H_
#define SRC_CONNECTIVITY_BLUETOOTH_HCI_TRANSPORT_USB_BT_TRANSPORT_USB_H_

#include <fidl/fuchsia.hardware.bluetooth/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/sequence_checker.h>
#include <lib/driver/component/cpp/driver_base2.h>

#include <atomic>
#include <condition_variable>
#include <functional>
#include <memory>
#include <mutex>
#include <optional>
#include <queue>
#include <vector>

#include <usb-endpoint/usb-endpoint-client.h>
#include <usb/request-fidl.h>
#include <usb/usb.h>

#include "packet_reassembler.h"

namespace bt_transport_usb {

class Device;

// This class exists (rather than the implementation being on Device) to avoid the conflict between
// the two AckReceive methods which have the exact same signature.
class ScoConnectionServer : public fidl::Server<fuchsia_hardware_bluetooth::ScoConnection> {
  using SendHandler = fit::function<void(std::vector<uint8_t>&, SendCompleter::Sync&)>;
  using StopHandler = fit::function<void(void)>;

 public:
  ScoConnectionServer(async_dispatcher_t* dispatcher,
                      fidl::ServerEnd<fuchsia_hardware_bluetooth::ScoConnection> server_end,
                      SendHandler send_handler, StopHandler stop_handler,
                      fit::function<void(fidl::UnbindInfo)> close_handler);

  fit::result<fidl::OneWayError> OnReceive(const fuchsia_hardware_bluetooth::ScoPacket& payload) {
    return fidl::SendEvent(binding_)->OnReceive(payload);
  }

  // fuchsia_hardware_bluetooth::ScoConnection overrides.
  void Send(SendRequest& request, SendCompleter::Sync& completer) override;
  void AckReceive(AckReceiveCompleter::Sync& completer) override;
  void Stop(StopCompleter::Sync& completer) override;
  void handle_unknown_method(
      ::fidl::UnknownMethodMetadata<fuchsia_hardware_bluetooth::ScoConnection> metadata,
      ::fidl::UnknownMethodCompleter::Sync& completer) override;

 private:
  SendHandler send_handler_;
  StopHandler stop_handler_;
  fidl::ServerBinding<fuchsia_hardware_bluetooth::ScoConnection> binding_;
};

// This driver can be bound to devices requiring the ZX_PROTOCOL_BT_TRANSPORT protocol, but this
// driver actually implements the ZX_PROTOCOL_BT_HCI protocol. Drivers that bind to
// ZX_PROTOCOL_BT_HCI should never bind to this driver directly, but instead bind to a vendor
// driver.
class Device final : public fdf::DriverBase2,
                     public fidl::Server<fuchsia_hardware_bluetooth::HciTransport>,
                     public fidl::Server<fuchsia_hardware_bluetooth::Snoop> {
 public:
  Device();
  ~Device() override;

  // fdf::DriverBase2 overrides:
  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

  // fuchsia_hardware_bluetooth::HciTransport protocol overrides.
  void Send(SendRequest& request, SendCompleter::Sync& completer) override;
  void AckReceive(AckReceiveCompleter::Sync& completer) override;
  void ConfigureSco(ConfigureScoRequest& request, ConfigureScoCompleter::Sync& completer) override;
  void handle_unknown_method(
      ::fidl::UnknownMethodMetadata<fuchsia_hardware_bluetooth::HciTransport> metadata,
      ::fidl::UnknownMethodCompleter::Sync& completer) override;

  // fuchsia_hardware_bluetooth::Snoop protocol overrides.
  void AcknowledgePackets(AcknowledgePacketsRequest& request,
                          AcknowledgePacketsCompleter::Sync& completer) override;
  void handle_unknown_method(
      ::fidl::UnknownMethodMetadata<fuchsia_hardware_bluetooth::Snoop> metadata,
      ::fidl::UnknownMethodCompleter::Sync& completer) override;

  std::mutex& mutex() { return mutex_; }

 private:
  struct IsocEndpointDescriptors {
    usb_endpoint_descriptor_t in;
    usb_endpoint_descriptor_t out;
  };

  enum class SnoopPacketType {
    kCommand,
    kEvent,
    kAclData,
    kScoData,
    kIsoData,
  };

  enum class EndpointKind : uint8_t {
    kInterrupt,
    kBulkIn,
    kBulkOut,
    kIsocIn,
    kIsocOut,
  };

  struct CompletionConfig {
    size_t max_buf_size;
    bool invalidate_cache;
    bool require_sco_active;
    bool ignore_stall;
    bool ignore_canceled;
    bool drain_inactive_cancel;
    const char* label;
  };

  enum class CompletionAction : uint8_t {
    kProcessed,
    kStalled,
    kCanceledInactive,
    kIgnored,
    kFatalError,
  };

  template <typename PayloadFn>
  CompletionAction ProcessCompletionLocked(usb::EndpointClient<Device>& ep,
                                           fuchsia_hardware_usb_endpoint::Completion& completion,
                                           const CompletionConfig& cfg,
                                           std::optional<zx_status_t>& error_status,
                                           PayloadFn&& on_payload) __TA_REQUIRES(mutex_);

  void ReadIsocInterfaces(usb_desc_iter_t* config_desc_iter);

  zx_status_t InitEndpoint(usb::EndpointClient<Device>& ep, uint8_t ep_addr,
                           fidl::ClientEnd<fuchsia_hardware_usb::Usb>& usb_fidl, size_t req_count,
                           size_t buf_size, const char* name, EndpointKind kind);

  void ShutdownEndpoints() __TA_EXCLUDES(mutex_);

  void OnEndpointUnbind(EndpointKind kind, const char* name, fidl::UnbindInfo info);

  size_t QueueInRequestsLocked(usb::EndpointClient<Device>& ep, size_t transfer_size,
                               const char* name) __TA_REQUIRES(mutex_);

  void QueueAclReadRequestsLocked() __TA_REQUIRES(mutex_);

  void QueueScoReadRequestsLocked() __TA_REQUIRES(mutex_);

  void QueueInterruptRequestsLocked() __TA_REQUIRES(mutex_);

  void SnoopChannelWrite(enum SnoopPacketType type, bool is_received, const uint8_t* bytes,
                         size_t length) __TA_REQUIRES(dispatcher_checker_);

  // Posts |task| to |dispatcher()| and skips execution if |*dispatcher_alive_| was cleared during
  // Stop() or Start() rollback. Safe to call from any thread.
  template <typename Callable>
  void PostToDispatcher(Callable&& task);

  void RequestRemoveLocked() __TA_REQUIRES(dispatcher_checker_);

  void HciEventComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

  void HciAclReadComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

  void HciAclWriteComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

  void HciScoReadComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

  // Called by |sco_reassembler_| when a packet is recombined. Marshals packet delivery onto
  // |dispatcher()| without accessing |mutex_|-guarded state.
  void OnScoReassemblerPacket(cpp20::span<const uint8_t> packet);

  void HciScoWriteComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

  void OnScoData(std::vector<uint8_t>&,
                 fidl::Server<fuchsia_hardware_bluetooth::ScoConnection>::SendCompleter::Sync&);
  void OnScoStop();
  zx_status_t StopSco() __TA_REQUIRES(dispatcher_checker_) __TA_EXCLUDES(mutex_);

  void HandleUsbResponseError(zx_status_t status, const char* req_description);

  std::mutex mutex_;

  // Set during Start() and never modified after.
  usb_protocol_t usb_ = {};

  async::synchronization_checker dispatcher_checker_;

  // Cleared on |dispatcher()| during Stop() and Start() rollback (and in ~Device() as a fallback).
  // Tasks posted via PostToDispatcher() capture a copy of this shared_ptr and skip execution if
  // false so they never dereference |this| after Stop().
  const std::shared_ptr<std::atomic<bool>> dispatcher_alive_ =
      std::make_shared<std::atomic<bool>>(true);

  // Set during binding and never modified after.
  std::optional<usb_endpoint_descriptor_t> bulk_out_endp_desc_;
  std::optional<usb_endpoint_descriptor_t> bulk_in_endp_desc_;
  std::optional<usb_endpoint_descriptor_t> intr_endp_desc_;
  uint16_t intr_max_packet_ = 0;

  // The alternate setting of the ISOC (SCO) interface.
  uint8_t isoc_alt_setting_ __TA_GUARDED(mutex_) = 0;

  // True while SCO isochronous endpoints are enabled and accepting transfers.
  bool sco_active_ __TA_GUARDED(mutex_) = false;

  // Set during bind, never modified afterwards.
  std::vector<IsocEndpointDescriptors> isoc_endp_descriptors_;

  // for accumulating HCI events
  uint8_t event_buffer_[fuchsia_hardware_bluetooth::kEventMax] __TA_GUARDED(mutex_);
  size_t event_buffer_offset_ __TA_GUARDED(mutex_) = 0u;
  size_t event_buffer_packet_length_ __TA_GUARDED(mutex_) = 0u;

  PacketReassembler<fuchsia_hardware_bluetooth::kScoPacketMax> sco_reassembler_
      __TA_GUARDED(mutex_);

  // Enqueue the completer when queuing an ACL packet send request. Take out a completer and reply
  // when the packet is sent (i.e. |HciAclWriteComplete| is called).
  std::queue<SendCompleter::Async> acl_completer_queue_ __TA_GUARDED(dispatcher_checker_);

  // When a SCO data packet is queued to the isochronous OUT endpoint, the corresponding completer
  // callback is queued here and invoked when that packet completes.
  std::queue<fit::function<void(void)>> sco_callback_queue_ __TA_GUARDED(dispatcher_checker_);

  size_t pending_sco_read_request_count_ __TA_GUARDED(mutex_) = 0u;
  size_t pending_sco_write_request_count_ __TA_GUARDED(mutex_) = 0u;
  std::condition_variable sco_reads_drained_cnd_;
  std::condition_variable sco_writes_drained_cnd_;

  // Whether or not we are being stopped.
  bool unbound_ __TA_GUARDED(mutex_) = false;

  // Latched once any USB completion encounters a fatal error so subsequent completion events or
  // outbound sends before Stop() do not mis-reply completers or re-queue transfers.
  bool usb_error_ __TA_GUARDED(mutex_) = false;

  // Per-endpoint unbind flags set by OnEndpointUnbind().
  bool intr_unbound_ __TA_GUARDED(mutex_) = false;
  bool bulk_in_unbound_ __TA_GUARDED(mutex_) = false;
  bool bulk_out_unbound_ __TA_GUARDED(mutex_) = false;
  bool isoc_in_unbound_ __TA_GUARDED(mutex_) = false;
  bool isoc_out_unbound_ __TA_GUARDED(mutex_) = false;

  // Set to true when self-removal via take_node() has been requested.
  bool remove_requested_ __TA_GUARDED(dispatcher_checker_) = false;

  // When |snoop_seq_| - |acked_snoop_seq_| > |kSeqNumMaxDiff|, it means that the receiver of
  // snoop packets can't catch up the speed that the driver sends packets. Drop snoop packets if
  // this happens.
  static constexpr uint64_t kSeqNumMaxDiff = 20;

  // This is the sequence number of the snoop packets that this driver sends out. The receiver will
  // need to ack the packets with their sequence number, and the driver will record the highest
  // acked sequence number with |acked_snoop_seq_|.
  uint64_t snoop_seq_ __TA_GUARDED(dispatcher_checker_) = 0;
  uint64_t acked_snoop_seq_ __TA_GUARDED(dispatcher_checker_) = 0;

  // When |acked_snoop_seq_| fails to catch up |snoop_seq_|, the driver will drop the snoop packets
  // until |acked_snoop_seq_| catches up. Only one warning log should be emitted during this
  // process, instead of for all the snoop packets after the failure starts happening. This boolean
  // is to mark whether the log has been emitted in each failure.
  bool snoop_warning_emitted_ __TA_GUARDED(dispatcher_checker_) = false;

  std::optional<ScoConnectionServer> sco_connection_server_ __TA_GUARDED(dispatcher_checker_);
  fidl::ServerBindingGroup<fuchsia_hardware_bluetooth::HciTransport> hci_transport_binding_
      __TA_GUARDED(dispatcher_checker_);
  std::optional<fidl::ServerBinding<fuchsia_hardware_bluetooth::Snoop>> snoop_server_
      __TA_GUARDED(dispatcher_checker_);

  // Dedicated loop for USB EndpointClient completion and unbind callbacks so blocking teardown or
  // SCO drain operations on |dispatcher()| cannot deadlock waiting for USB completions.
  async::Loop ep_loop_{&kAsyncLoopConfigNoAttachToCurrentThread};

  // Declare EndpointClients last so their destructors disable and drain callbacks before driver
  // state (mutexes, buffers, queues, and counters) is destroyed.
  usb::EndpointClient<Device> intr_ep_{usb::EndpointType::INTERRUPT, this,
                                       std::mem_fn(&Device::HciEventComplete)};
  usb::EndpointClient<Device> bulk_in_ep_{usb::EndpointType::BULK, this,
                                          std::mem_fn(&Device::HciAclReadComplete)};
  usb::EndpointClient<Device> bulk_out_ep_{usb::EndpointType::BULK, this,
                                           std::mem_fn(&Device::HciAclWriteComplete)};
  usb::EndpointClient<Device> isoc_in_ep_{usb::EndpointType::ISOCHRONOUS, this,
                                          std::mem_fn(&Device::HciScoReadComplete)};
  usb::EndpointClient<Device> isoc_out_ep_{usb::EndpointType::ISOCHRONOUS, this,
                                           std::mem_fn(&Device::HciScoWriteComplete)};
};

}  // namespace bt_transport_usb

#endif  // SRC_CONNECTIVITY_BLUETOOTH_HCI_TRANSPORT_USB_BT_TRANSPORT_USB_H_
