// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/adb/testing/client/adb_client.h"

#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.request/cpp/fidl.h>
#include <fidl/fuchsia.testing.adb/cpp/fidl.h>
#include <lib/fidl/cpp/channel.h>
#include <lib/zx/vmo.h>

#include <algorithm>
#include <array>
#include <cstdint>
#include <cstring>
#include <deque>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <unordered_map>
#include <vector>

#include <gtest/gtest.h>
#include <usb/descriptors.h>

#include "src/developer/adb/third_party/adb/adb-protocol.h"
#include "src/lib/testing/loop_fixture/real_loop_fixture.h"

namespace {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace frequest = fuchsia_hardware_usb_request;

template <typename T>
void AppendDescriptor(std::vector<uint8_t>& buf, const T& desc) {
  const auto* bytes = reinterpret_cast<const uint8_t*>(&desc);
  buf.insert(buf.end(), bytes, bytes + sizeof(T));
}

usb_configuration_descriptor_t MakeConfigDesc() {
  return usb_configuration_descriptor_t{
      .b_length = sizeof(usb_configuration_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
      .w_total_length = 0,
      .b_num_interfaces = 1,
      .b_configuration_value = 1,
      .i_configuration = 0,
      .bm_attributes = 0x80,
      .b_max_power = 250,
  };
}

usb_interface_info_descriptor_t MakeInterfaceDesc(uint8_t intf_num, uint8_t alt_setting,
                                                  uint8_t cls, uint8_t sub_cls, uint8_t proto) {
  return usb_interface_info_descriptor_t{
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = intf_num,
      .b_alternate_setting = alt_setting,
      .b_num_endpoints = 2,
      .b_interface_class = cls,
      .b_interface_sub_class = sub_cls,
      .b_interface_protocol = proto,
      .i_interface = 0,
  };
}

usb_interface_info_descriptor_t MakeAdbInterfaceDesc(uint8_t intf_num = 0,
                                                     uint8_t alt_setting = 0) {
  return MakeInterfaceDesc(intf_num, alt_setting, 0xFF, 0x42, 0x01);
}

usb_interface_assoc_descriptor_t MakeIadDesc(uint8_t first_intf = 0, uint8_t intf_count = 1) {
  return usb_interface_assoc_descriptor_t{
      .b_length = sizeof(usb_interface_assoc_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
      .b_first_interface = first_intf,
      .b_interface_count = intf_count,
      .b_function_class = 0xEF,
      .b_function_sub_class = 0x02,
      .b_function_protocol = 0x01,
      .i_function = 0,
  };
}

usb_endpoint_info_descriptor_t MakeEndpointDesc(uint8_t address, fdescriptor::EndpointType type) {
  return usb_endpoint_info_descriptor_t{
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = address,
      .bm_attributes = fidl::ToUnderlying(type),
      .w_max_packet_size = 512,
      .b_interval = 0,
  };
}

usb_ss_ep_comp_descriptor_info_t MakeSsEpCompDesc() {
  return usb_ss_ep_comp_descriptor_info_t{
      .b_length = sizeof(usb_ss_ep_comp_descriptor_info_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
      .b_max_burst = 0,
      .bm_attributes = 0,
      .w_bytes_per_interval = 0,
  };
}

std::vector<uint8_t> MakeHeader(uint32_t command, uint32_t arg0, uint32_t arg1,
                                uint32_t data_length) {
  amessage msg{};
  msg.command = command;
  msg.arg0 = arg0;
  msg.arg1 = arg1;
  msg.data_length = data_length;
  msg.data_check = 0;
  msg.magic = command ^ 0xffffffffu;
  std::vector<uint8_t> out(sizeof(msg));
  memcpy(out.data(), &msg, sizeof(msg));
  return out;
}

std::vector<uint8_t> ToBytes(std::string_view text) {
  return std::vector<uint8_t>(text.begin(), text.end());
}

class FakeEndpoint : public fidl::Server<fendpoint::Endpoint> {
 public:
  void Bind(async_dispatcher_t* dispatcher, fidl::ServerEnd<fendpoint::Endpoint> server_end) {
    binding_.emplace(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  void Close() { binding_.reset(); }

  void GetInfo(GetInfoCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }

  void GetAlignmentInfo(GetAlignmentInfoCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }

  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
    completer.Reply({{}});
  }

  void UnregisterVmos(UnregisterVmosRequest& request,
                      UnregisterVmosCompleter::Sync& completer) override {
    completer.Reply({{}, {}});
  }

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    for (auto& req : request.req()) {
      queued_.push_back(std::move(req));
    }
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override { completer.Reply(fit::ok()); }

  void CompleteBatch(std::vector<fendpoint::Completion> completions) {
    ASSERT_TRUE(binding_.has_value());
    ASSERT_TRUE(fidl::SendEvent(*binding_)->OnCompletion(std::move(completions)).is_ok());
  }

  frequest::Request PopRequest() {
    EXPECT_FALSE(queued_.empty());
    frequest::Request req = std::move(queued_.front());
    queued_.pop_front();
    return req;
  }

  bool empty() const { return queued_.empty(); }
  size_t queued_count() const { return queued_.size(); }

 private:
  std::optional<fidl::ServerBinding<fendpoint::Endpoint>> binding_;
  std::deque<frequest::Request> queued_;
};

class AdbClientTest : public gtest::RealLoopFixture {
 protected:
  static constexpr size_t kVmoSize = 16384;
  // VMO IDs of the client's bulk OUT requests: just enough for one packet's header and payload.
  static constexpr std::array<uint64_t, 2> kWriteVmoIds = {1, 2};

  void SetUp() override {
    auto client_endpoints = fidl::Endpoints<fuchsia_testing_adb::Client>::Create();
    auto in_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
    auto out_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();

    ASSERT_EQ(zx::vmo::create(kVmoSize, 0, &bulk_in_vmo_), ZX_OK);
    zx::vmo client_vmo;
    ASSERT_EQ(bulk_in_vmo_.duplicate(ZX_RIGHT_SAME_RIGHTS, &client_vmo), ZX_OK);

    std::unordered_map<uint64_t, zx::vmo> client_write_vmos;
    for (uint64_t vmo_id : kWriteVmoIds) {
      zx::vmo vmo;
      ASSERT_EQ(zx::vmo::create(kVmoSize, 0, &vmo), ZX_OK);
      ASSERT_EQ(vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &client_write_vmos[vmo_id]), ZX_OK);
      bulk_out_vmos_.emplace(vmo_id, std::move(vmo));
    }

    bulk_in_server_.Bind(dispatcher(), std::move(in_endpoints.server));
    bulk_out_server_.Bind(dispatcher(), std::move(out_endpoints.server));

    impl_ = std::make_unique<AdbClientImpl>(dispatcher());
    impl_->SetEndpointsForTesting(std::move(in_endpoints.client), std::move(out_endpoints.client),
                                  std::move(client_vmo), std::move(client_write_vmos));
    impl_binding_.emplace(dispatcher(), std::move(client_endpoints.server), impl_.get(),
                          fidl::kIgnoreBindingClosure);
    client_.Bind(std::move(client_endpoints.client), dispatcher());
  }

  void CompleteNextReadWithVmo(std::span<const uint8_t> bytes, size_t expected_read_size) {
    RunLoopUntil([&]() { return !bulk_in_server_.empty(); });
    frequest::Request req = bulk_in_server_.PopRequest();
    ASSERT_TRUE(req.data().has_value());
    ASSERT_EQ(req.data()->size(), 1u);
    const auto& region = (*req.data())[0];
    ASSERT_TRUE(region.vmo_id().has_value());
    EXPECT_EQ(region.size(), expected_read_size);

    ASSERT_LE(bytes.size(), kVmoSize);
    if (!bytes.empty()) {
      ASSERT_EQ(bulk_in_vmo_.write(bytes.data(), 0, bytes.size()), ZX_OK);
    }

    std::vector<fendpoint::Completion> completions;
    completions.emplace_back(std::move(
        fendpoint::Completion().request(std::move(req)).status(ZX_OK).transfer_size(bytes.size())));
    bulk_in_server_.CompleteBatch(std::move(completions));
  }

  // Returns the bytes that the bulk OUT request |req| sends.
  std::vector<uint8_t> ReadOutRequest(const frequest::Request& req) {
    if (!req.data().has_value() || req.data()->size() != 1 ||
        !(*req.data())[0].vmo_id().has_value()) {
      ADD_FAILURE() << "Expected a bulk OUT request with a single VMO buffer region";
      return {};
    }
    const auto& region = (*req.data())[0];
    const uint64_t vmo_id = region.vmo_id().value();
    auto vmo_it = bulk_out_vmos_.find(vmo_id);
    if (vmo_it == bulk_out_vmos_.end()) {
      ADD_FAILURE() << "Unknown bulk OUT VMO ID " << vmo_id;
      return {};
    }
    const uint64_t offset = region.offset().value_or(0);
    const uint64_t size = region.size().value_or(0);
    if (offset > kVmoSize || size > kVmoSize - offset) {
      ADD_FAILURE() << "Bulk OUT region out of bounds: offset=" << offset << " size=" << size;
      return {};
    }
    std::vector<uint8_t> data(size);
    EXPECT_EQ(vmo_it->second.read(data.data(), offset, size), ZX_OK);
    return data;
  }

  // Returns a completion of the bulk OUT request |req| with |status| and |transfer_size| bytes
  // sent.
  static fendpoint::Completion OutCompletion(frequest::Request req, size_t transfer_size,
                                             zx_status_t status = ZX_OK) {
    return std::move(fendpoint::Completion()
                         .request(std::move(req))
                         .status(status)
                         .transfer_size(transfer_size));
  }

  // Completes the bulk OUT request |req| with |status|, reporting |transfer_size| bytes sent.
  void CompleteOutRequest(frequest::Request req, size_t transfer_size, zx_status_t status = ZX_OK) {
    std::vector<fendpoint::Completion> completions;
    completions.emplace_back(OutCompletion(std::move(req), transfer_size, status));
    bulk_out_server_.CompleteBatch(std::move(completions));
  }

  // Pops and completes the next bulk OUT transfer, returning the bytes it sent.
  std::vector<uint8_t> PopOutTransfer() {
    RunLoopUntil([&]() { return !bulk_out_server_.empty(); });
    frequest::Request req = bulk_out_server_.PopRequest();
    std::vector<uint8_t> data = ReadOutRequest(req);
    CompleteOutRequest(std::move(req), data.size());
    return data;
  }

  // Pops and completes the next packet sent on bulk OUT. Like host adb, the client must send the
  // header in a transfer of its own, followed by the payload, if any, in a separate transfer queued
  // along with it. Sets |*out_short| to whether all of the packet's transfers are marked short.
  amessage PopOutPacketHeader(std::string* out_payload = nullptr, bool* out_short = nullptr) {
    RunLoopUntil([&]() { return !bulk_out_server_.empty(); });
    frequest::Request header_req = bulk_out_server_.PopRequest();
    bool is_short = header_req.short_().value_or(false);
    const std::vector<uint8_t> header = ReadOutRequest(header_req);
    amessage msg{};
    EXPECT_EQ(header.size(), sizeof(amessage));
    // Leave |msg| zeroed if the header is malformed, so its payload isn't checked as well.
    if (header.size() == sizeof(amessage)) {
      memcpy(&msg, header.data(), sizeof(msg));
    }
    std::vector<fendpoint::Completion> completions;
    completions.emplace_back(OutCompletion(std::move(header_req), header.size()));

    std::vector<uint8_t> payload;
    if (msg.data_length > 0) {
      EXPECT_FALSE(bulk_out_server_.empty()) << "Payload wasn't queued along with its header";
      if (!bulk_out_server_.empty()) {
        frequest::Request payload_req = bulk_out_server_.PopRequest();
        is_short = is_short && payload_req.short_().value_or(false);
        payload = ReadOutRequest(payload_req);
        completions.emplace_back(OutCompletion(std::move(payload_req), payload.size()));
      }
      EXPECT_EQ(payload.size(), msg.data_length);
      uint32_t checksum = 0;
      for (uint8_t b : payload) {
        checksum += b;
      }
      EXPECT_EQ(msg.data_check, checksum);
    }
    // Complete the packet's transfers together, so the client gets all of its requests back before
    // it handles anything else.
    bulk_out_server_.CompleteBatch(std::move(completions));

    if (out_payload != nullptr) {
      out_payload->assign(payload.begin(), payload.end());
    }
    if (out_short != nullptr) {
      *out_short = is_short;
    }
    return msg;
  }

  std::string PerformHandshake(const std::string& banner = "device::",
                               uint32_t max_payload = MAX_PAYLOAD) {
    bool connected = false;
    std::string received_banner;
    client_->Connect().ThenExactlyOnce([&](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        received_banner = result->banner();
      }
      connected = true;
    });

    std::string cnxn_payload;
    amessage cnxn = PopOutPacketHeader(&cnxn_payload);
    EXPECT_EQ(cnxn.command, static_cast<uint32_t>(A_CNXN));
    EXPECT_EQ(cnxn_payload, std::string("host::\0", 7));

    CompleteNextReadWithVmo(
        MakeHeader(A_CNXN, A_VERSION, max_payload, static_cast<uint32_t>(banner.size())), kVmoSize);
    if (!banner.empty()) {
      CompleteNextReadWithVmo(ToBytes(banner), banner.size());
    }

    RunLoopUntil([&]() { return connected; });
    EXPECT_EQ(received_banner, banner);
    return received_banner;
  }

  FakeEndpoint bulk_in_server_;
  FakeEndpoint bulk_out_server_;
  zx::vmo bulk_in_vmo_;
  // Test-side handles to the client's bulk OUT VMOs, by VMO ID.
  std::unordered_map<uint64_t, zx::vmo> bulk_out_vmos_;
  std::unique_ptr<AdbClientImpl> impl_;
  std::optional<fidl::ServerBinding<fuchsia_testing_adb::Client>> impl_binding_;
  fidl::Client<fuchsia_testing_adb::Client> client_;
};

TEST_F(AdbClientTest, MultiPacketConnectAndPacketAlignedWrite) {
  PerformHandshake("device::ro.product.name=test;");

  bool done = false;
  std::string output;
  client_->ExecuteCommand({"echo test"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      output = result->output();
    }
    done = true;
  });

  std::string open_payload;
  amessage open_msg = PopOutPacketHeader(&open_payload);
  EXPECT_EQ(open_msg.command, static_cast<uint32_t>(A_OPEN));
  EXPECT_EQ(open_payload, std::string("shell:echo test\0", 16));
  const uint32_t local_id = open_msg.arg0;
  constexpr uint32_t kRemoteId = 7;

  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, local_id, 0), kVmoSize);

  // Send a 4096-byte (512-byte aligned) WRTE payload across separate header and payload reads.
  // QueueReadRequest must request exactly 4096 bytes so the transfer completes without a ZLP.
  constexpr size_t kAlignedPayloadSize = 4096;
  std::vector<uint8_t> payload(kAlignedPayloadSize, 'A');
  CompleteNextReadWithVmo(MakeHeader(A_WRTE, kRemoteId, local_id, kAlignedPayloadSize), kVmoSize);
  CompleteNextReadWithVmo(payload, kAlignedPayloadSize);

  amessage ack = PopOutPacketHeader();
  EXPECT_EQ(ack.command, static_cast<uint32_t>(A_OKAY));
  EXPECT_EQ(ack.arg0, local_id);
  EXPECT_EQ(ack.arg1, kRemoteId);
  EXPECT_EQ(ack.data_length, 0u);

  CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemoteId, local_id, 0), kVmoSize);
  RunLoopUntil([&]() { return done; });
  EXPECT_EQ(output, std::string(kAlignedPayloadSize, 'A'));
}

TEST_F(AdbClientTest, MultiChunkWriteExceeding16KiB) {
  PerformHandshake();

  bool done = false;
  std::string output;
  client_->ExecuteCommand({"big"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      output = result->output();
    }
    done = true;
  });

  amessage open_msg = PopOutPacketHeader();
  const uint32_t local_id = open_msg.arg0;
  constexpr uint32_t kRemoteId = 9;
  constexpr size_t kTotalSize = 20480;

  CompleteNextReadWithVmo(MakeHeader(A_WRTE, kRemoteId, local_id, kTotalSize), kVmoSize);
  CompleteNextReadWithVmo(std::vector<uint8_t>(16384, 'B'), 16384);
  CompleteNextReadWithVmo(std::vector<uint8_t>(4096, 'C'), 4096);

  amessage ack = PopOutPacketHeader();
  EXPECT_EQ(ack.command, static_cast<uint32_t>(A_OKAY));

  CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemoteId, local_id, 0), kVmoSize);
  RunLoopUntil([&]() { return done; });
  EXPECT_EQ(output, std::string(16384, 'B') + std::string(4096, 'C'));
}

TEST_F(AdbClientTest, FailedOkayResetsSessionAndFailsCommand) {
  PerformHandshake();

  bool done = false;
  zx_status_t err_status = ZX_OK;
  client_->ExecuteCommand({"fail-ack"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_error());
    if (result.is_error() && result.error_value().is_domain_error()) {
      err_status = result.error_value().domain_error();
    }
    done = true;
  });

  amessage open_msg = PopOutPacketHeader();
  const uint32_t local_id = open_msg.arg0;
  constexpr uint32_t kRemoteId = 3;

  // Unbind bulk OUT before the WRTE arrives so SendOkay() fails synchronously in OnCompletion.
  impl_->UnbindBulkOutForTesting();

  std::vector<uint8_t> pkt = MakeHeader(A_WRTE, kRemoteId, local_id, 4);
  pkt.insert(pkt.end(), {'t', 'e', 's', 't'});
  CompleteNextReadWithVmo(pkt, kVmoSize);

  RunLoopUntil([&]() { return done; });
  EXPECT_EQ(err_status, ZX_ERR_BAD_STATE);
  RunLoopUntilIdle();
  EXPECT_TRUE(bulk_in_server_.empty());

  // Handshake state was reset, so a subsequent ExecuteCommand is rejected with ZX_ERR_BAD_STATE.
  bool second_done = false;
  client_->ExecuteCommand({"after-error"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_error());
    if (result.is_error() && result.error_value().is_domain_error()) {
      EXPECT_EQ(result.error_value().domain_error(), ZX_ERR_BAD_STATE);
    }
    second_done = true;
  });
  RunLoopUntil([&]() { return second_done; });
}

TEST_F(AdbClientTest, BulkOutPeerClosedResetsSessionAndFailsCommand) {
  PerformHandshake();

  bool done = false;
  zx_status_t err_status = ZX_OK;
  client_->ExecuteCommand({"peer-closed"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_error());
    if (result.is_error() && result.error_value().is_domain_error()) {
      err_status = result.error_value().domain_error();
    }
    done = true;
  });
  (void)PopOutPacketHeader();

  bulk_out_server_.Close();
  RunLoopUntil([&]() { return done; });
  EXPECT_EQ(err_status, ZX_ERR_PEER_CLOSED);

  bool second_done = false;
  client_->ExecuteCommand({"after-close"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_error());
    if (result.is_error() && result.error_value().is_domain_error()) {
      EXPECT_EQ(result.error_value().domain_error(), ZX_ERR_BAD_STATE);
    }
    second_done = true;
  });
  RunLoopUntil([&]() { return second_done; });
}

TEST_F(AdbClientTest, BulkOutCompletionErrorResetsSessionAndFailsCommand) {
  PerformHandshake();

  bool done = false;
  zx_status_t err_status = ZX_OK;
  client_->ExecuteCommand({"out-io-error"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_error());
    if (result.is_error() && result.error_value().is_domain_error()) {
      err_status = result.error_value().domain_error();
    }
    done = true;
  });

  amessage open_msg = PopOutPacketHeader();
  const uint32_t local_id = open_msg.arg0;
  constexpr uint32_t kRemoteId = 4;

  std::vector<uint8_t> pkt = MakeHeader(A_WRTE, kRemoteId, local_id, 4);
  pkt.insert(pkt.end(), {'t', 'e', 's', 't'});
  CompleteNextReadWithVmo(pkt, kVmoSize);

  RunLoopUntil([&]() { return !bulk_out_server_.empty(); });
  frequest::Request ack_req = bulk_out_server_.PopRequest();
  CompleteOutRequest(std::move(ack_req), 0, ZX_ERR_IO);

  RunLoopUntil([&]() { return done; });
  EXPECT_EQ(err_status, ZX_ERR_IO);

  bool second_done = false;
  client_->ExecuteCommand({"after-out-error"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_error());
    if (result.is_error() && result.error_value().is_domain_error()) {
      EXPECT_EQ(result.error_value().domain_error(), ZX_ERR_BAD_STATE);
    }
    second_done = true;
  });
  RunLoopUntil([&]() { return second_done; });

  // Verify the failed bulk OUT request was returned to write_reqs_ before returning early.
  PerformHandshake();
}

TEST_F(AdbClientTest, BulkOutPoolExhaustionReturnsShouldWaitAndRecovers) {
  PerformHandshake();

  bool done = false;
  zx_status_t err_status = ZX_OK;
  client_->ExecuteCommand({"exhaust"}).Then([&](auto& result) {
    EXPECT_TRUE(result.is_error());
    if (result.is_error() && result.error_value().is_domain_error()) {
      err_status = result.error_value().domain_error();
    }
    done = true;
  });

  // Hold the A_OPEN's header and payload requests in flight on bulk_out_server_ so write_reqs_ is
  // empty.
  RunLoopUntil([&]() { return bulk_out_server_.queued_count() == 2; });
  frequest::Request open_header_req = bulk_out_server_.PopRequest();
  frequest::Request open_payload_req = bulk_out_server_.PopRequest();
  const std::vector<uint8_t> open_header = ReadOutRequest(open_header_req);
  ASSERT_EQ(open_header.size(), sizeof(amessage));
  amessage open_msg{};
  memcpy(&open_msg, open_header.data(), sizeof(open_msg));
  EXPECT_EQ(open_msg.command, static_cast<uint32_t>(A_OPEN));

  // Delivering A_WRTE triggers SendOkay(), which must fail with ZX_ERR_SHOULD_WAIT.
  std::vector<uint8_t> wrte = MakeHeader(A_WRTE, 12, open_msg.arg0, 4);
  wrte.insert(wrte.end(), {'t', 'e', 's', 't'});
  CompleteNextReadWithVmo(wrte, kVmoSize);

  RunLoopUntil([&]() { return done; });
  EXPECT_EQ(err_status, ZX_ERR_SHOULD_WAIT);
  EXPECT_TRUE(bulk_out_server_.empty());

  // Completing the in-flight A_OPEN requests returns them to write_reqs_, allowing a new handshake.
  CompleteOutRequest(std::move(open_header_req), sizeof(amessage));
  CompleteOutRequest(std::move(open_payload_req), open_msg.data_length);
  RunLoopUntilIdle();

  PerformHandshake();
}

TEST_F(AdbClientTest, PacketIsNotSentWithoutRoomForItsPayload) {
  PerformHandshake("device::", /*max_payload=*/512);

  // 800 bytes of input are sent as a 512-byte WRTE followed by a 288-byte one.
  std::optional<fidl::Result<fuchsia_testing_adb::Client::RunService>> run_result;
  client_->RunService({"sync:", std::vector<uint8_t>(800, 'i')}).Then([&](auto& result) {
    run_result = std::move(result);
  });
  const uint32_t local_id = PopOutPacketHeader().arg0;
  constexpr uint32_t kRemoteId = 13;
  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, local_id, 0), kVmoSize);
  std::string first_write;
  EXPECT_EQ(PopOutPacketHeader(&first_write).command, static_cast<uint32_t>(A_WRTE));
  EXPECT_EQ(first_write.size(), 512u);

  // Hold the OKAY acknowledging the device's output in flight, so only one request is free.
  std::vector<uint8_t> wrte = MakeHeader(A_WRTE, kRemoteId, local_id, 2);
  wrte.insert(wrte.end(), {'o', 'k'});
  CompleteNextReadWithVmo(wrte, kVmoSize);
  RunLoopUntil([&]() { return !bulk_out_server_.empty(); });
  frequest::Request okay_req = bulk_out_server_.PopRequest();

  // When the device acknowledges the first WRTE, the second one needs two requests. Sending it
  // fails without sending its header on its own.
  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, local_id, 0), kVmoSize);
  RunLoopUntil([&]() { return run_result.has_value(); });
  ASSERT_TRUE(run_result->is_error());
  ASSERT_TRUE(run_result->error_value().is_domain_error());
  EXPECT_EQ(run_result->error_value().domain_error(), ZX_ERR_SHOULD_WAIT);
  RunLoopUntilIdle();
  EXPECT_TRUE(bulk_out_server_.empty());

  // Completing the OKAY frees both requests again, allowing a new handshake.
  CompleteOutRequest(std::move(okay_req), sizeof(amessage));
  RunLoopUntilIdle();
  PerformHandshake();
}

TEST_F(AdbClientTest, UnsolicitedWriteAfterCloseIsDiscarded) {
  PerformHandshake();

  bool done1 = false;
  std::string out1;
  client_->ExecuteCommand({"first"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      out1 = result->output();
    }
    done1 = true;
  });

  amessage open1 = PopOutPacketHeader();
  const uint32_t local1 = open1.arg0;
  constexpr uint32_t kRemote1 = 5;

  std::vector<uint8_t> wrte1 = MakeHeader(A_WRTE, kRemote1, local1, 2);
  wrte1.insert(wrte1.end(), {'o', 'k'});
  CompleteNextReadWithVmo(wrte1, kVmoSize);
  EXPECT_EQ(PopOutPacketHeader().command, static_cast<uint32_t>(A_OKAY));

  CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemote1, local1, 0), kVmoSize);
  RunLoopUntil([&]() { return done1; });
  EXPECT_EQ(out1, "ok");

  // Deliver a late WRTE for the closed stream across two packets; it must be discarded.
  CompleteNextReadWithVmo(MakeHeader(A_WRTE, kRemote1, local1, 6), kVmoSize);
  CompleteNextReadWithVmo(std::vector<uint8_t>{'s', 't', 'a', 'l', 'e', '!'}, 6);
  RunLoopUntilIdle();
  EXPECT_TRUE(bulk_out_server_.empty());

  // Next command should receive only its own payload.
  bool done2 = false;
  std::string out2;
  client_->ExecuteCommand({"second"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      out2 = result->output();
    }
    done2 = true;
  });

  amessage open2 = PopOutPacketHeader();
  std::vector<uint8_t> wrte2 = MakeHeader(A_WRTE, 6, open2.arg0, 3);
  wrte2.insert(wrte2.end(), {'n', 'e', 'w'});
  CompleteNextReadWithVmo(wrte2, kVmoSize);
  EXPECT_EQ(PopOutPacketHeader().command, static_cast<uint32_t>(A_OKAY));
  CompleteNextReadWithVmo(MakeHeader(A_CLSE, 6, open2.arg0, 0), kVmoSize);

  RunLoopUntil([&]() { return done2; });
  EXPECT_EQ(out2, "new");
}

TEST_F(AdbClientTest, ConnectWhileCommandActiveReturnsShouldWait) {
  PerformHandshake();

  bool cmd_done = false;
  std::string output;
  client_->ExecuteCommand({"busy"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      output = result->output();
    }
    cmd_done = true;
  });

  amessage open_msg = PopOutPacketHeader();

  bool connect_done = false;
  client_->Connect().ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_error());
    if (result.is_error() && result.error_value().is_domain_error()) {
      EXPECT_EQ(result.error_value().domain_error(), ZX_ERR_SHOULD_WAIT);
    }
    connect_done = true;
  });
  RunLoopUntil([&]() { return connect_done; });
  EXPECT_FALSE(cmd_done);

  // The active command must still complete cleanly.
  CompleteNextReadWithVmo(MakeHeader(A_CLSE, 11, open_msg.arg0, 0), kVmoSize);
  RunLoopUntil([&]() { return cmd_done; });
  EXPECT_TRUE(output.empty());
}

TEST_F(AdbClientTest, FatalCompletionErrorResetsSessionAndStopsBatch) {
  PerformHandshake();

  bool cmd_done = false;
  client_->ExecuteCommand({"malformed"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_error());
    if (result.is_error() && result.error_value().is_domain_error()) {
      EXPECT_EQ(result.error_value().domain_error(), ZX_ERR_IO);
    }
    cmd_done = true;
  });
  (void)PopOutPacketHeader();

  RunLoopUntil([&]() { return !bulk_in_server_.empty(); });
  frequest::Request req1 = bulk_in_server_.PopRequest();

  // Send a batch whose first completion has an out-of-bounds VMO transfer_size followed by a
  // second completion. OnCompletion must reset session state and return early without re-queuing.
  std::vector<fendpoint::Completion> completions;
  completions.emplace_back(std::move(
      fendpoint::Completion().request(std::move(req1)).status(ZX_OK).transfer_size(kVmoSize + 1)));
  completions.emplace_back(std::move(fendpoint::Completion().status(ZX_OK).transfer_size(0)));
  bulk_in_server_.CompleteBatch(std::move(completions));

  RunLoopUntil([&]() { return cmd_done; });
  RunLoopUntilIdle();
  EXPECT_TRUE(bulk_in_server_.empty());

  // Handshake must be cleared so subsequent ExecuteCommand fails with ZX_ERR_BAD_STATE.
  bool next_done = false;
  client_->ExecuteCommand({"after-oob"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_error());
    if (result.is_error() && result.error_value().is_domain_error()) {
      EXPECT_EQ(result.error_value().domain_error(), ZX_ERR_BAD_STATE);
    }
    next_done = true;
  });
  RunLoopUntil([&]() { return next_done; });
}

TEST_F(AdbClientTest, HeaderSplitAcrossShortTransfers) {
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> connect_result;
  client_->Connect().Then([&](auto& result) { connect_result = std::move(result); });
  (void)PopOutPacketHeader();

  const std::string banner = "recovery::ro.product.name=test";
  std::vector<uint8_t> header =
      MakeHeader(A_CNXN, A_VERSION, 4096, static_cast<uint32_t>(banner.size()));

  CompleteNextReadWithVmo(std::span<const uint8_t>(header).subspan(0, 10), kVmoSize);
  CompleteNextReadWithVmo(std::span<const uint8_t>(header).subspan(10), kVmoSize);
  CompleteNextReadWithVmo(ToBytes(banner), banner.size());

  RunLoopUntil([&]() { return connect_result.has_value(); });
  ASSERT_TRUE(connect_result->is_ok());
  EXPECT_EQ((*connect_result)->banner(), banner);
}

TEST_F(AdbClientTest, InvalidMagicResetsSession) {
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> connect_result;
  client_->Connect().Then([&](auto& result) { connect_result = std::move(result); });
  (void)PopOutPacketHeader();

  std::vector<uint8_t> bad = MakeHeader(A_CNXN, A_VERSION, 4096, 0);
  bad[offsetof(amessage, magic)] ^= 0x1;
  CompleteNextReadWithVmo(bad, kVmoSize);

  RunLoopUntil([&]() { return connect_result.has_value(); });
  ASSERT_TRUE(connect_result->is_error());
  ASSERT_TRUE(connect_result->error_value().is_domain_error());
  EXPECT_EQ(connect_result->error_value().domain_error(), ZX_ERR_IO_DATA_INTEGRITY);

  // Subsequent Connect() should recover cleanly.
  EXPECT_EQ(PerformHandshake("device::recovered", 4096), "device::recovered");
}

TEST_F(AdbClientTest, OversizedDataLengthResetsSession) {
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> connect_result;
  client_->Connect().Then([&](auto& result) { connect_result = std::move(result); });
  (void)PopOutPacketHeader();

  CompleteNextReadWithVmo(MakeHeader(A_CNXN, A_VERSION, 4096, MAX_PAYLOAD + 1), kVmoSize);

  RunLoopUntil([&]() { return connect_result.has_value(); });
  ASSERT_TRUE(connect_result->is_error());
  ASSERT_TRUE(connect_result->error_value().is_domain_error());
  EXPECT_EQ(connect_result->error_value().domain_error(), ZX_ERR_IO_DATA_INTEGRITY);
}

TEST_F(AdbClientTest, ConcurrentConnectReturnsShouldWait) {
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> first_result;
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> second_result;
  client_->Connect().Then([&](auto& result) { first_result = std::move(result); });
  (void)PopOutPacketHeader();

  client_->Connect().Then([&](auto& result) { second_result = std::move(result); });
  RunLoopUntil([&]() { return second_result.has_value(); });
  ASSERT_TRUE(second_result->is_error());
  ASSERT_TRUE(second_result->error_value().is_domain_error());
  EXPECT_EQ(second_result->error_value().domain_error(), ZX_ERR_SHOULD_WAIT);
  EXPECT_FALSE(first_result.has_value());

  const std::string banner = "device::";
  CompleteNextReadWithVmo(MakeHeader(A_CNXN, A_VERSION, 4096, static_cast<uint32_t>(banner.size())),
                          kVmoSize);
  CompleteNextReadWithVmo(ToBytes(banner), banner.size());

  RunLoopUntil([&]() { return first_result.has_value(); });
  ASSERT_TRUE(first_result->is_ok());
  EXPECT_EQ((*first_result)->banner(), banner);
}

TEST_F(AdbClientTest, AuthReturnsNotSupported) {
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> connect_result;
  client_->Connect().Then([&](auto& result) { connect_result = std::move(result); });
  (void)PopOutPacketHeader();

  const std::vector<uint8_t> token(20, 0xaa);
  CompleteNextReadWithVmo(MakeHeader(A_AUTH, 1, 0, static_cast<uint32_t>(token.size())), kVmoSize);
  CompleteNextReadWithVmo(token, token.size());

  RunLoopUntil([&]() { return connect_result.has_value(); });
  ASSERT_TRUE(connect_result->is_error());
  ASSERT_TRUE(connect_result->error_value().is_domain_error());
  EXPECT_EQ(connect_result->error_value().domain_error(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(AdbClientTest, ConnectWithZeroMaxPayloadResetsSession) {
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> connect_result;
  client_->Connect().Then([&](auto& result) { connect_result = std::move(result); });
  (void)PopOutPacketHeader();

  CompleteNextReadWithVmo(MakeHeader(A_CNXN, A_VERSION, 0, 0), kVmoSize);

  RunLoopUntil([&]() { return connect_result.has_value(); });
  ASSERT_TRUE(connect_result->is_error());
  ASSERT_TRUE(connect_result->error_value().is_domain_error());
  EXPECT_EQ(connect_result->error_value().domain_error(), ZX_ERR_IO_DATA_INTEGRITY);
}

TEST_F(AdbClientTest, CloseWithUnexpectedRemoteIdFailsStream) {
  PerformHandshake();

  std::optional<fidl::Result<fuchsia_testing_adb::Client::RunService>> run_result;
  client_->RunService({"shell:id", {}}).Then([&](auto& result) { run_result = std::move(result); });

  amessage open_msg = PopOutPacketHeader();
  ASSERT_EQ(open_msg.command, static_cast<uint32_t>(A_OPEN));
  const uint32_t local_id = open_msg.arg0;

  constexpr uint32_t kRemoteId = 42;
  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, local_id, 0), kVmoSize);
  CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemoteId + 1, local_id, 0), kVmoSize);

  RunLoopUntil([&]() { return run_result.has_value(); });
  ASSERT_TRUE(run_result->is_error());
  ASSERT_TRUE(run_result->error_value().is_domain_error());
  EXPECT_EQ(run_result->error_value().domain_error(), ZX_ERR_IO_DATA_INTEGRITY);
}

TEST_F(AdbClientTest, RejectedStreamReturnsNotSupported) {
  PerformHandshake();

  std::optional<fidl::Result<fuchsia_testing_adb::Client::RunService>> run_result;
  client_->RunService({"unsupported:", {}}).Then([&](auto& result) {
    run_result = std::move(result);
  });

  amessage open_msg = PopOutPacketHeader();
  CompleteNextReadWithVmo(MakeHeader(A_CLSE, 0, open_msg.arg0, 0), kVmoSize);

  RunLoopUntil([&]() { return run_result.has_value(); });
  ASSERT_TRUE(run_result->is_error());
  ASSERT_TRUE(run_result->error_value().is_domain_error());
  EXPECT_EQ(run_result->error_value().domain_error(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(AdbClientTest, SendPacketSetsShortFlag) {
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> connect_result;
  client_->Connect().Then([&](auto& result) { connect_result = std::move(result); });

  bool cnxn_short = false;
  EXPECT_EQ(PopOutPacketHeader(nullptr, &cnxn_short).command, static_cast<uint32_t>(A_CNXN));
  EXPECT_TRUE(cnxn_short);

  const std::string banner = "device::";
  CompleteNextReadWithVmo(MakeHeader(A_CNXN, A_VERSION, 4096, static_cast<uint32_t>(banner.size())),
                          kVmoSize);
  CompleteNextReadWithVmo(ToBytes(banner), banner.size());
  RunLoopUntil([&]() { return connect_result.has_value(); });
  ASSERT_TRUE(connect_result->is_ok());

  // A 512-byte payload is sent as an exact 512-byte-multiple bulk OUT transfer.
  const std::string long_service = "shell:" + std::string(1500, 'a');
  const std::vector<uint8_t> input(512, 0x55);
  std::optional<fidl::Result<fuchsia_testing_adb::Client::RunService>> run_result;
  client_->RunService({long_service, input}).Then([&](auto& result) {
    run_result = std::move(result);
  });

  bool open_short = false;
  std::string open_payload;
  amessage open_msg = PopOutPacketHeader(&open_payload, &open_short);
  EXPECT_EQ(open_msg.command, static_cast<uint32_t>(A_OPEN));
  EXPECT_TRUE(open_short);
  EXPECT_EQ(open_payload, long_service + '\0');
  const uint32_t local_id = open_msg.arg0;

  constexpr uint32_t kRemoteId = 7;
  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, local_id, 0), kVmoSize);

  bool wrte_short = false;
  std::string wrte_payload;
  amessage wrte_msg = PopOutPacketHeader(&wrte_payload, &wrte_short);
  EXPECT_EQ(wrte_msg.command, static_cast<uint32_t>(A_WRTE));
  EXPECT_TRUE(wrte_short);
  EXPECT_EQ(wrte_payload, std::string(512, '\x55'));

  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, local_id, 0), kVmoSize);
  CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemoteId, local_id, 0), kVmoSize);

  RunLoopUntil([&]() { return run_result.has_value(); });
  EXPECT_TRUE(run_result->is_ok());
}

TEST_F(AdbClientTest, RunServiceSendsPayloadFillingBulkOutBuffer) {
  PerformHandshake();

  // The header is sent in a transfer of its own, so a WRTE's payload can fill a whole bulk OUT
  // buffer (kVmoSize bytes) when the device's max_payload allows it.
  const std::vector<uint8_t> input(kVmoSize, 0x5a);
  std::optional<fidl::Result<fuchsia_testing_adb::Client::RunService>> run_result;
  client_->RunService({"sync:", input}).Then([&](auto& result) { run_result = std::move(result); });
  const uint32_t local_id = PopOutPacketHeader().arg0;
  constexpr uint32_t kRemoteId = 15;
  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, local_id, 0), kVmoSize);

  std::string wrte_payload;
  EXPECT_EQ(PopOutPacketHeader(&wrte_payload).command, static_cast<uint32_t>(A_WRTE));
  EXPECT_EQ(wrte_payload, std::string(kVmoSize, '\x5a'));

  // The whole input fit in that one WRTE, so nothing else is sent once the device acknowledges it.
  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, local_id, 0), kVmoSize);
  RunLoopUntilIdle();
  EXPECT_TRUE(bulk_out_server_.empty());

  CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemoteId, local_id, 0), kVmoSize);
  RunLoopUntil([&]() { return run_result.has_value(); });
  EXPECT_TRUE(run_result->is_ok());
}

TEST_F(AdbClientTest, SendPacketSendsHeaderAndPayloadAsSeparateTransfers) {
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> connect_result;
  client_->Connect().Then([&](auto& result) { connect_result = std::move(result); });

  // The CNXN's header and payload are queued together, as two transfers in that order.
  RunLoopUntil([&]() { return !bulk_out_server_.empty(); });
  ASSERT_EQ(bulk_out_server_.queued_count(), 2u);
  const std::vector<uint8_t> header = PopOutTransfer();
  ASSERT_EQ(header.size(), sizeof(amessage));
  amessage cnxn{};
  memcpy(&cnxn, header.data(), sizeof(cnxn));
  EXPECT_EQ(cnxn.command, static_cast<uint32_t>(A_CNXN));
  EXPECT_EQ(cnxn.data_length, 7u);
  EXPECT_EQ(PopOutTransfer(), ToBytes(std::string_view("host::\0", 7)));

  const std::string banner = "device::";
  CompleteNextReadWithVmo(
      MakeHeader(A_CNXN, A_VERSION, MAX_PAYLOAD, static_cast<uint32_t>(banner.size())), kVmoSize);
  CompleteNextReadWithVmo(ToBytes(banner), banner.size());
  RunLoopUntil([&]() { return connect_result.has_value(); });
  ASSERT_TRUE(connect_result->is_ok());

  // A packet without a payload, such as the OKAY acknowledging the device's output, is a single
  // transfer.
  client_->ExecuteCommand({"echo"}).Then([](auto&) {});
  const uint32_t local_id = PopOutPacketHeader().arg0;
  constexpr uint32_t kRemoteId = 3;
  std::vector<uint8_t> wrte = MakeHeader(A_WRTE, kRemoteId, local_id, 1);
  wrte.push_back('\n');
  CompleteNextReadWithVmo(wrte, kVmoSize);
  RunLoopUntil([&]() { return !bulk_out_server_.empty(); });
  RunLoopUntilIdle();
  ASSERT_EQ(bulk_out_server_.queued_count(), 1u);
  EXPECT_EQ(PopOutPacketHeader().command, static_cast<uint32_t>(A_OKAY));
}

TEST_F(AdbClientTest, RunServiceFlowControlAndReadAccumulation) {
  PerformHandshake("device::", /*max_payload=*/512);

  // 800 bytes splits into 512 + 288 when max_payload is 512.
  std::vector<uint8_t> input(800);
  for (size_t i = 0; i < input.size(); ++i) {
    input[i] = static_cast<uint8_t>(i & 0xff);
  }
  std::optional<fidl::Result<fuchsia_testing_adb::Client::RunService>> run_result;
  client_->RunService({"sync:", input}).Then([&](auto& result) { run_result = std::move(result); });

  amessage open_msg = PopOutPacketHeader();
  const uint32_t local_id = open_msg.arg0;

  constexpr uint32_t kRemoteId = 11;
  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, local_id, 0), kVmoSize);

  // Only the first 512-byte WRTE (its header and payload) should be sent before the device ACKs
  // it.
  RunLoopUntil([&]() { return !bulk_out_server_.empty(); });
  RunLoopUntilIdle();
  ASSERT_EQ(bulk_out_server_.queued_count(), 2u);
  std::string chunk1;
  EXPECT_EQ(PopOutPacketHeader(&chunk1).command, static_cast<uint32_t>(A_WRTE));
  EXPECT_EQ(chunk1.size(), 512u);

  // ACK first chunk -> second 288-byte WRTE is sent.
  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, local_id, 0), kVmoSize);
  RunLoopUntil([&]() { return !bulk_out_server_.empty(); });
  RunLoopUntilIdle();
  ASSERT_EQ(bulk_out_server_.queued_count(), 2u);
  std::string chunk2;
  EXPECT_EQ(PopOutPacketHeader(&chunk2).command, static_cast<uint32_t>(A_WRTE));
  EXPECT_EQ(chunk2.size(), 288u);

  // ACK second chunk, then send two inbound WRTEs and verify each triggers an A_OKAY.
  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, local_id, 0), kVmoSize);
  const std::string part1 = "hello ";
  CompleteNextReadWithVmo(
      MakeHeader(A_WRTE, kRemoteId, local_id, static_cast<uint32_t>(part1.size())), kVmoSize);
  CompleteNextReadWithVmo(ToBytes(part1), part1.size());
  amessage ack1 = PopOutPacketHeader();
  EXPECT_EQ(ack1.command, static_cast<uint32_t>(A_OKAY));
  EXPECT_EQ(ack1.arg0, local_id);
  EXPECT_EQ(ack1.arg1, kRemoteId);

  const std::string part2 = "world";
  CompleteNextReadWithVmo(
      MakeHeader(A_WRTE, kRemoteId, local_id, static_cast<uint32_t>(part2.size())), kVmoSize);
  CompleteNextReadWithVmo(ToBytes(part2), part2.size());
  EXPECT_EQ(PopOutPacketHeader().command, static_cast<uint32_t>(A_OKAY));

  CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemoteId, local_id, 0), kVmoSize);
  RunLoopUntil([&]() { return run_result.has_value(); });
  ASSERT_TRUE(run_result->is_ok());
  EXPECT_EQ((*run_result)->output(), ToBytes("hello world"));
}

TEST_F(AdbClientTest, StaleLocalIdPacketsAreIgnored) {
  PerformHandshake();

  // First stream: open and close to obtain a previous local_id.
  std::optional<fidl::Result<fuchsia_testing_adb::Client::RunService>> first_result;
  client_->RunService({"shell:first", {}}).Then([&](auto& result) {
    first_result = std::move(result);
  });
  const uint32_t stale_local_id = PopOutPacketHeader().arg0;

  constexpr uint32_t kRemoteId = 20;
  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, stale_local_id, 0), kVmoSize);
  CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemoteId, stale_local_id, 0), kVmoSize);
  RunLoopUntil([&]() { return first_result.has_value(); });
  ASSERT_TRUE(first_result->is_ok());

  // Second stream: stale WRTE and CLSE targeting stale_local_id must be ignored.
  std::optional<fidl::Result<fuchsia_testing_adb::Client::RunService>> second_result;
  client_->RunService({"shell:second", {}}).Then([&](auto& result) {
    second_result = std::move(result);
  });
  const uint32_t active_local_id = PopOutPacketHeader().arg0;
  ASSERT_NE(active_local_id, stale_local_id);

  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, active_local_id, 0), kVmoSize);

  const std::string stale_data = "stale";
  CompleteNextReadWithVmo(
      MakeHeader(A_WRTE, kRemoteId, stale_local_id, static_cast<uint32_t>(stale_data.size())),
      kVmoSize);
  CompleteNextReadWithVmo(ToBytes(stale_data), stale_data.size());
  CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemoteId, stale_local_id, 0), kVmoSize);
  RunLoopUntilIdle();
  EXPECT_FALSE(second_result.has_value());
  EXPECT_TRUE(bulk_out_server_.empty());

  const std::string live_data = "live";
  CompleteNextReadWithVmo(
      MakeHeader(A_WRTE, kRemoteId, active_local_id, static_cast<uint32_t>(live_data.size())),
      kVmoSize);
  CompleteNextReadWithVmo(ToBytes(live_data), live_data.size());
  CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemoteId, active_local_id, 0), kVmoSize);

  RunLoopUntil([&]() { return second_result.has_value(); });
  ASSERT_TRUE(second_result->is_ok());
  EXPECT_EQ((*second_result)->output(), ToBytes(live_data));
}

TEST_F(AdbClientTest, ReconnectSendsNewHandshake) {
  EXPECT_EQ(PerformHandshake("device::first"), "device::first");

  // A connected client always has a read pending, which also gets the answer to a new CNXN
  // without queuing another read.
  RunLoopUntilIdle();
  ASSERT_EQ(bulk_in_server_.queued_count(), 1u);
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> connect_result;
  client_->Connect().Then([&](auto& result) { connect_result = std::move(result); });
  std::string cnxn_payload;
  amessage cnxn = PopOutPacketHeader(&cnxn_payload);
  EXPECT_EQ(cnxn.command, static_cast<uint32_t>(A_CNXN));
  EXPECT_EQ(cnxn_payload, std::string("host::\0", 7));
  RunLoopUntilIdle();
  EXPECT_EQ(bulk_in_server_.queued_count(), 1u);

  const std::string banner = "recovery::second";
  CompleteNextReadWithVmo(
      MakeHeader(A_CNXN, A_VERSION, MAX_PAYLOAD, static_cast<uint32_t>(banner.size())), kVmoSize);
  CompleteNextReadWithVmo(ToBytes(banner), banner.size());
  RunLoopUntil([&]() { return connect_result.has_value(); });
  ASSERT_TRUE(connect_result->is_ok());
  EXPECT_EQ((*connect_result)->banner(), banner);
}

TEST_F(AdbClientTest, RunServiceBeforeConnectReturnsBadState) {
  std::optional<fidl::Result<fuchsia_testing_adb::Client::RunService>> run_result;
  client_->RunService({"shell:id", {}}).Then([&](auto& result) { run_result = std::move(result); });

  RunLoopUntil([&]() { return run_result.has_value(); });
  ASSERT_TRUE(run_result->is_error());
  ASSERT_TRUE(run_result->error_value().is_domain_error());
  EXPECT_EQ(run_result->error_value().domain_error(), ZX_ERR_BAD_STATE);
}

TEST_F(AdbClientTest, RunServiceOversizedDestinationReturnsOutOfRange) {
  PerformHandshake("device::", /*max_payload=*/32);

  std::optional<fidl::Result<fuchsia_testing_adb::Client::RunService>> run_result;
  client_->RunService({std::string(32, 'a'), {}}).Then([&](auto& result) {
    run_result = std::move(result);
  });

  RunLoopUntil([&]() { return run_result.has_value(); });
  ASSERT_TRUE(run_result->is_error());
  ASSERT_TRUE(run_result->error_value().is_domain_error());
  EXPECT_EQ(run_result->error_value().domain_error(), ZX_ERR_OUT_OF_RANGE);
}

TEST_F(AdbClientTest, CloseWithZeroRemoteIdAfterOpenFailsStream) {
  PerformHandshake();

  std::optional<fidl::Result<fuchsia_testing_adb::Client::RunService>> run_result;
  client_->RunService({"shell:id", {}}).Then([&](auto& result) { run_result = std::move(result); });

  const uint32_t local_id = PopOutPacketHeader().arg0;
  constexpr uint32_t kRemoteId = 42;
  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, local_id, 0), kVmoSize);
  CompleteNextReadWithVmo(MakeHeader(A_CLSE, 0, local_id, 0), kVmoSize);

  RunLoopUntil([&]() { return run_result.has_value(); });
  ASSERT_TRUE(run_result->is_error());
  ASSERT_TRUE(run_result->error_value().is_domain_error());
  EXPECT_EQ(run_result->error_value().domain_error(), ZX_ERR_IO_DATA_INTEGRITY);
}

TEST_F(AdbClientTest, NonUtf8BannerAndExecuteOutputReturnDataIntegrity) {
  // Invalid UTF-8 in A_CNXN banner must return a clean domain error without closing the channel.
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> connect_result;
  client_->Connect().Then([&](auto& result) { connect_result = std::move(result); });
  (void)PopOutPacketHeader();

  const std::vector<uint8_t> bad_utf8 = {'d', 'e', 'v', 0xff, 0xfe};
  CompleteNextReadWithVmo(
      MakeHeader(A_CNXN, A_VERSION, 4096, static_cast<uint32_t>(bad_utf8.size())), kVmoSize);
  CompleteNextReadWithVmo(bad_utf8, bad_utf8.size());

  RunLoopUntil([&]() { return connect_result.has_value(); });
  ASSERT_TRUE(connect_result->is_error());
  ASSERT_TRUE(connect_result->error_value().is_domain_error());
  EXPECT_EQ(connect_result->error_value().domain_error(), ZX_ERR_IO_DATA_INTEGRITY);

  // Channel stays open and a valid handshake succeeds.
  PerformHandshake();

  // Invalid UTF-8 in ExecuteCommand output returns ZX_ERR_IO_DATA_INTEGRITY without closing.
  std::optional<fidl::Result<fuchsia_testing_adb::Client::ExecuteCommand>> exec_result;
  client_->ExecuteCommand({"cat /bin/data"}).Then([&](auto& result) {
    exec_result = std::move(result);
  });
  const uint32_t exec_local_id = PopOutPacketHeader().arg0;
  constexpr uint32_t kRemoteId = 15;
  CompleteNextReadWithVmo(
      MakeHeader(A_WRTE, kRemoteId, exec_local_id, static_cast<uint32_t>(bad_utf8.size())),
      kVmoSize);
  CompleteNextReadWithVmo(bad_utf8, bad_utf8.size());
  EXPECT_EQ(PopOutPacketHeader().command, static_cast<uint32_t>(A_OKAY));
  CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemoteId, exec_local_id, 0), kVmoSize);

  RunLoopUntil([&]() { return exec_result.has_value(); });
  ASSERT_TRUE(exec_result->is_error());
  ASSERT_TRUE(exec_result->error_value().is_domain_error());
  EXPECT_EQ(exec_result->error_value().domain_error(), ZX_ERR_IO_DATA_INTEGRITY);

  // RunService returns arbitrary non-UTF-8 bytes intact on the same session.
  std::optional<fidl::Result<fuchsia_testing_adb::Client::RunService>> run_result;
  client_->RunService({"sync:", {}}).Then([&](auto& result) { run_result = std::move(result); });
  const uint32_t svc_local_id = PopOutPacketHeader().arg0;
  CompleteNextReadWithVmo(
      MakeHeader(A_WRTE, kRemoteId, svc_local_id, static_cast<uint32_t>(bad_utf8.size())),
      kVmoSize);
  CompleteNextReadWithVmo(bad_utf8, bad_utf8.size());
  EXPECT_EQ(PopOutPacketHeader().command, static_cast<uint32_t>(A_OKAY));
  CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemoteId, svc_local_id, 0), kVmoSize);

  RunLoopUntil([&]() { return run_result.has_value(); });
  ASSERT_TRUE(run_result->is_ok());
  EXPECT_EQ((*run_result)->output(), bad_utf8);
}

TEST_F(AdbClientTest, OutputExceedingFidlLimitReturnsBufferTooSmall) {
  PerformHandshake();

  constexpr uint32_t kRemoteId = 31;
  auto send_stream_output = [&](size_t total_bytes) {
    std::optional<fidl::Result<fuchsia_testing_adb::Client::RunService>> run_result;
    client_->RunService({"sync:", {}}).Then([&](auto& result) { run_result = std::move(result); });
    const uint32_t local_id = PopOutPacketHeader().arg0;

    size_t sent = 0;
    while (sent < total_bytes) {
      const size_t chunk = std::min(kVmoSize, total_bytes - sent);
      CompleteNextReadWithVmo(MakeHeader(A_WRTE, kRemoteId, local_id, static_cast<uint32_t>(chunk)),
                              kVmoSize);
      CompleteNextReadWithVmo(std::vector<uint8_t>(chunk, 'z'), chunk);
      EXPECT_EQ(PopOutPacketHeader().command, static_cast<uint32_t>(A_OKAY));
      sent += chunk;
    }
    CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemoteId, local_id, 0), kVmoSize);
    RunLoopUntil([&]() { return run_result.has_value(); });
    return std::move(*run_result);
  };

  // Exactly kMaxReplyPayloadBytes succeeds.
  auto ok_result = send_stream_output(AdbClientImpl::kMaxReplyPayloadBytes);
  ASSERT_TRUE(ok_result.is_ok());
  EXPECT_EQ(ok_result->output().size(), AdbClientImpl::kMaxReplyPayloadBytes);

  // Pushing 1 byte past the limit drains to CLSE and returns ZX_ERR_BUFFER_TOO_SMALL.
  auto overflow_result = send_stream_output(AdbClientImpl::kMaxReplyPayloadBytes + 1);
  ASSERT_TRUE(overflow_result.is_error());
  ASSERT_TRUE(overflow_result.error_value().is_domain_error());
  EXPECT_EQ(overflow_result.error_value().domain_error(), ZX_ERR_BUFFER_TOO_SMALL);

  // Session remains healthy for subsequent streams.
  auto recovery_result = send_stream_output(16);
  ASSERT_TRUE(recovery_result.is_ok());
  EXPECT_EQ(recovery_result->output().size(), 16u);
}

TEST_F(AdbClientTest, SendNextWriteFailureResetsSessionAndStopsBatch) {
  PerformHandshake();

  std::optional<fidl::Result<fuchsia_testing_adb::Client::RunService>> run_result;
  client_->RunService({"sync:", ToBytes("payload")}).Then([&](auto& result) {
    run_result = std::move(result);
  });
  const uint32_t local_id = PopOutPacketHeader().arg0;

  // Unbind bulk OUT before A_OKAY so SendNextWrite() fails when opening the stream.
  impl_->UnbindBulkOutForTesting();

  // Pack A_OKAY followed by A_CLSE in the same read; OnCompletion must reset and return early.
  std::vector<uint8_t> combined = MakeHeader(A_OKAY, 9, local_id, 0);
  std::vector<uint8_t> clse = MakeHeader(A_CLSE, 9, local_id, 0);
  combined.insert(combined.end(), clse.begin(), clse.end());
  CompleteNextReadWithVmo(combined, kVmoSize);

  RunLoopUntil([&]() { return run_result.has_value(); });
  ASSERT_TRUE(run_result->is_error());
  ASSERT_TRUE(run_result->error_value().is_domain_error());
  EXPECT_EQ(run_result->error_value().domain_error(), ZX_ERR_BAD_STATE);
  RunLoopUntilIdle();
  EXPECT_TRUE(bulk_in_server_.empty());
}

TEST(ParseAdbBulkEndpointsTest, FindsAdbInterfaceSkippingNonAdbAndNonBulkEndpoints) {
  std::vector<uint8_t> descriptors;
  AppendDescriptor(descriptors, MakeConfigDesc());

  // Preceding non-ADB interfaces (protocol, class, and subclass mismatches) with bulk endpoints.
  AppendDescriptor(descriptors, MakeInterfaceDesc(0, 0, 0xFF, 0x42, 0x03));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x81, fdescriptor::EndpointType::kBulk));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x01, fdescriptor::EndpointType::kBulk));

  AppendDescriptor(descriptors, MakeInterfaceDesc(1, 0, 0x08, 0x42, 0x01));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x82, fdescriptor::EndpointType::kBulk));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x02, fdescriptor::EndpointType::kBulk));

  AppendDescriptor(descriptors, MakeInterfaceDesc(2, 0, 0xFF, 0x43, 0x01));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x83, fdescriptor::EndpointType::kBulk));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x03, fdescriptor::EndpointType::kBulk));

  // Only non-ADB interfaces so far must return ZX_ERR_NOT_FOUND.
  auto non_adb_only = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
  ASSERT_TRUE(non_adb_only.is_error());
  EXPECT_EQ(non_adb_only.status_value(), ZX_ERR_NOT_FOUND);

  // Valid ADB interface with non-bulk (interrupt/isoch) and companion descriptors interleaved.
  AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/3, /*alt_setting=*/0));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x84, fdescriptor::EndpointType::kInterrupt));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x04, fdescriptor::EndpointType::kIsochronous));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x06, fdescriptor::EndpointType::kBulk));
  AppendDescriptor(descriptors, MakeSsEpCompDesc());
  AppendDescriptor(descriptors, MakeEndpointDesc(0x87, fdescriptor::EndpointType::kBulk));
  AppendDescriptor(descriptors, MakeSsEpCompDesc());

  auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->bulk_in, 0x87u);
  EXPECT_EQ(result->bulk_out, 0x06u);
}

TEST(ParseAdbBulkEndpointsTest, SkipsNonZeroAlternateSettingAndFindsAltZero) {
  std::vector<uint8_t> descriptors;
  AppendDescriptor(descriptors, MakeConfigDesc());

  // Non-zero alternate setting must be ignored.
  AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0, /*alt_setting=*/1));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x81, fdescriptor::EndpointType::kBulk));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x01, fdescriptor::EndpointType::kBulk));

  auto alt_only = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
  ASSERT_TRUE(alt_only.is_error());
  EXPECT_EQ(alt_only.status_value(), ZX_ERR_NOT_FOUND);

  // Subsequent default alternate setting (0) is selected.
  AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0, /*alt_setting=*/0));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x82, fdescriptor::EndpointType::kBulk));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x02, fdescriptor::EndpointType::kBulk));

  auto found = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
  ASSERT_TRUE(found.is_ok());
  EXPECT_EQ(found->bulk_in, 0x82u);
  EXPECT_EQ(found->bulk_out, 0x02u);

  // A trailing non-zero alt setting after the valid alt-0 interface must not override it.
  AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0, /*alt_setting=*/2));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x85, fdescriptor::EndpointType::kBulk));
  AppendDescriptor(descriptors, MakeEndpointDesc(0x05, fdescriptor::EndpointType::kBulk));

  auto with_trailing_alt = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
  ASSERT_TRUE(with_trailing_alt.is_ok());
  EXPECT_EQ(with_trailing_alt->bulk_in, 0x82u);
  EXPECT_EQ(with_trailing_alt->bulk_out, 0x02u);
}

TEST(ParseAdbBulkEndpointsTest, InterfaceAssociationBoundaryTerminatesInterfaceScan) {
  // Complete ADB interface followed by an IAD succeeds and stops before trailing descriptors.
  {
    std::vector<uint8_t> descriptors;
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x81, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x02, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeIadDesc(/*first_intf=*/1, /*intf_count=*/2));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x89, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/1));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x85, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x06, fdescriptor::EndpointType::kBulk));

    auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
    ASSERT_TRUE(result.is_ok());
    EXPECT_EQ(result->bulk_in, 0x81u);
    EXPECT_EQ(result->bulk_out, 0x02u);
  }

  // Incomplete ADB interface (only bulk IN) followed by IAD + unrelated interface with bulk OUT
  // must not pair across the IAD boundary.
  {
    std::vector<uint8_t> descriptors;
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x81, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeIadDesc(/*first_intf=*/1, /*intf_count=*/1));
    AppendDescriptor(descriptors, MakeInterfaceDesc(1, 0, 0x0A, 0x00, 0x00));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x02, fdescriptor::EndpointType::kBulk));

    auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // Incomplete ADB interface (only bulk IN) followed directly by IAD + stray bulk OUT endpoint
  // (without an intervening interface descriptor) must also fail, proving the IAD itself resets
  // interface tracking.
  {
    std::vector<uint8_t> descriptors;
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x81, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeIadDesc(/*first_intf=*/1, /*intf_count=*/1));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x02, fdescriptor::EndpointType::kBulk));

    auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }
}

TEST(ParseAdbBulkEndpointsTest, IncompleteAdbInterfaceSkipsToSecondValidOrReturnsNotFound) {
  // Missing bulk OUT alone returns ZX_ERR_NOT_FOUND.
  {
    std::vector<uint8_t> descriptors;
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x81, fdescriptor::EndpointType::kBulk));

    auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // Missing bulk IN alone returns ZX_ERR_NOT_FOUND.
  {
    std::vector<uint8_t> descriptors;
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x01, fdescriptor::EndpointType::kBulk));

    auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // Two incomplete ADB interfaces (IN-only then OUT-only) must not pair across interfaces.
  {
    std::vector<uint8_t> descriptors;
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x81, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/1));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x02, fdescriptor::EndpointType::kBulk));

    auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // Incomplete ADB interface (missing bulk OUT) followed by a complete second ADB interface.
  {
    std::vector<uint8_t> descriptors;
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x81, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/1));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x82, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x02, fdescriptor::EndpointType::kBulk));

    auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
    ASSERT_TRUE(result.is_ok());
    EXPECT_EQ(result->bulk_in, 0x82u);
    EXPECT_EQ(result->bulk_out, 0x02u);
  }

  // Incomplete ADB interface (missing bulk IN) followed by a complete second ADB interface.
  {
    std::vector<uint8_t> descriptors;
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x01, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/1));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x83, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x03, fdescriptor::EndpointType::kBulk));

    auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
    ASSERT_TRUE(result.is_ok());
    EXPECT_EQ(result->bulk_in, 0x83u);
    EXPECT_EQ(result->bulk_out, 0x03u);
  }
}

TEST(ParseAdbBulkEndpointsTest, MalformedAndTruncatedDescriptorsHandledSafely) {
  auto append_valid_adb = [](std::vector<uint8_t>& buf) {
    AppendDescriptor(buf, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(buf, MakeEndpointDesc(0x81, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(buf, MakeEndpointDesc(0x02, fdescriptor::EndpointType::kBulk));
  };

  // Empty buffer.
  {
    auto result = AdbClientImpl::ParseAdbBulkEndpoints({});
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // 1-byte truncated header.
  {
    const std::vector<uint8_t> buf = {0x04};
    auto result = AdbClientImpl::ParseAdbBulkEndpoints(buf);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // b_length == 0 must break cleanly without looping.
  {
    std::vector<uint8_t> buf = {0x00, fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface)};
    append_valid_adb(buf);
    auto result = AdbClientImpl::ParseAdbBulkEndpoints(buf);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // b_length == 1 (< sizeof(usb_descriptor_header_t)) must break cleanly without looping.
  {
    std::vector<uint8_t> buf = {0x01, fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface)};
    append_valid_adb(buf);
    auto result = AdbClientImpl::ParseAdbBulkEndpoints(buf);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // b_length exceeding remaining buffer (at offset 0 and after a valid preceding descriptor).
  {
    const std::vector<uint8_t> buf = {
        20, fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface), 0, 0, 0,
    };
    auto result = AdbClientImpl::ParseAdbBulkEndpoints(buf);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }
  {
    std::vector<uint8_t> buf;
    AppendDescriptor(buf, MakeConfigDesc());
    buf.push_back(sizeof(usb_interface_info_descriptor_t));
    buf.push_back(fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface));
    buf.push_back(0);  // Only 3 bytes remain, less than declared b_length.
    auto result = AdbClientImpl::ParseAdbBulkEndpoints(buf);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // Truncated kInterface (b_length < sizeof(usb_interface_info_descriptor_t)).
  {
    constexpr uint8_t kShortLen = sizeof(usb_interface_info_descriptor_t) - 1;
    std::vector<uint8_t> buf(kShortLen, 0);
    buf[0] = kShortLen;
    buf[1] = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface);
    append_valid_adb(buf);
    auto result = AdbClientImpl::ParseAdbBulkEndpoints(buf);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // Truncated kInterfaceAssociation (b_length < sizeof(usb_interface_assoc_descriptor_t)).
  {
    constexpr uint8_t kShortLen = sizeof(usb_interface_assoc_descriptor_t) - 1;
    std::vector<uint8_t> buf(kShortLen, 0);
    buf[0] = kShortLen;
    buf[1] = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation);
    append_valid_adb(buf);
    auto result = AdbClientImpl::ParseAdbBulkEndpoints(buf);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // Truncated kEndpoint (b_length < sizeof(usb_endpoint_info_descriptor_t)) inside ADB interface.
  {
    std::vector<uint8_t> buf;
    AppendDescriptor(buf, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(buf, MakeEndpointDesc(0x81, fdescriptor::EndpointType::kBulk));
    constexpr uint8_t kShortLen = sizeof(usb_endpoint_info_descriptor_t) - 1;
    const size_t ep_start = buf.size();
    buf.resize(ep_start + kShortLen, 0);
    buf[ep_start] = kShortLen;
    buf[ep_start + 1] = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint);
    AppendDescriptor(buf, MakeEndpointDesc(0x02, fdescriptor::EndpointType::kBulk));
    auto result = AdbClientImpl::ParseAdbBulkEndpoints(buf);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // Trailing malformed descriptor after an already-complete ADB interface returns the valid pair.
  {
    std::vector<uint8_t> buf;
    append_valid_adb(buf);
    buf.push_back(0x00);
    buf.push_back(fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint));
    auto result = AdbClientImpl::ParseAdbBulkEndpoints(buf);
    ASSERT_TRUE(result.is_ok());
    EXPECT_EQ(result->bulk_in, 0x81u);
    EXPECT_EQ(result->bulk_out, 0x02u);
  }
}

TEST(ParseAdbBulkEndpointsTest, ExtendedDescriptorsAdvanceByDeclaredLength) {
  std::vector<uint8_t> descriptors;

  // Extended IAD with 2 trailing bytes.
  usb_interface_assoc_descriptor_t iad = MakeIadDesc(/*first_intf=*/0, /*intf_count=*/1);
  iad.b_length = sizeof(usb_interface_assoc_descriptor_t) + 2;
  AppendDescriptor(descriptors, iad);
  descriptors.insert(descriptors.end(), {0x99, 0x88});

  // Extended ADB interface descriptor with 3 trailing bytes.
  usb_interface_info_descriptor_t intf = MakeAdbInterfaceDesc(/*intf_num=*/0, /*alt_setting=*/0);
  intf.b_length = sizeof(usb_interface_info_descriptor_t) + 3;
  AppendDescriptor(descriptors, intf);
  descriptors.insert(descriptors.end(), {0xAA, 0xBB, 0xCC});

  // Extended bulk IN endpoint descriptor with 2 trailing bytes.
  usb_endpoint_info_descriptor_t ep_in = MakeEndpointDesc(0x81, fdescriptor::EndpointType::kBulk);
  ep_in.b_length = sizeof(usb_endpoint_info_descriptor_t) + 2;
  AppendDescriptor(descriptors, ep_in);
  descriptors.insert(descriptors.end(), {0xDD, 0xEE});

  // Extended bulk OUT endpoint descriptor with 4 trailing bytes.
  usb_endpoint_info_descriptor_t ep_out = MakeEndpointDesc(0x02, fdescriptor::EndpointType::kBulk);
  ep_out.b_length = sizeof(usb_endpoint_info_descriptor_t) + 4;
  AppendDescriptor(descriptors, ep_out);
  descriptors.insert(descriptors.end(), {0x11, 0x22, 0x33, 0x44});

  auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->bulk_in, 0x81u);
  EXPECT_EQ(result->bulk_out, 0x02u);
}

TEST(ParseAdbBulkEndpointsTest, RejectsEndpointZeroBulkAddresses) {
  // Only EP0 IN (0x80) and EP0 OUT (0x00) must be rejected.
  {
    std::vector<uint8_t> descriptors;
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x80, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x00, fdescriptor::EndpointType::kBulk));

    auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // EP0 IN (0x80) with valid bulk OUT must be rejected (0x80 is non-zero but ep_num == 0).
  {
    std::vector<uint8_t> descriptors;
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x80, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x02, fdescriptor::EndpointType::kBulk));

    auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // Valid bulk IN with EP0 OUT (0x00) must be rejected.
  {
    std::vector<uint8_t> descriptors;
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x81, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x00, fdescriptor::EndpointType::kBulk));

    auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // EP0 bulk endpoints are ignored when valid non-EP0 bulk endpoints follow (and do not overwrite
  // them if they trail).
  {
    std::vector<uint8_t> descriptors;
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x80, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x00, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x83, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x04, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x80, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x00, fdescriptor::EndpointType::kBulk));

    auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
    ASSERT_TRUE(result.is_ok());
    EXPECT_EQ(result->bulk_in, 0x83u);
    EXPECT_EQ(result->bulk_out, 0x04u);
  }
}

TEST(ParseAdbBulkEndpointsTest, IgnoresReservedBitEndpointAddresses) {
  // Endpoints with reserved bits (0x70) set in b_endpoint_address must be ignored.
  {
    std::vector<uint8_t> descriptors;
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x91, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x12, fdescriptor::EndpointType::kBulk));

    auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
  }

  // Malformed reserved-bit endpoints must not overwrite or block valid bulk endpoints.
  {
    std::vector<uint8_t> descriptors;
    AppendDescriptor(descriptors, MakeAdbInterfaceDesc(/*intf_num=*/0));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x91, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x22, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x83, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x04, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0xf1, fdescriptor::EndpointType::kBulk));
    AppendDescriptor(descriptors, MakeEndpointDesc(0x42, fdescriptor::EndpointType::kBulk));

    auto result = AdbClientImpl::ParseAdbBulkEndpoints(descriptors);
    ASSERT_TRUE(result.is_ok());
    EXPECT_EQ(result->bulk_in, 0x83u);
    EXPECT_EQ(result->bulk_out, 0x04u);
  }
}

TEST_F(AdbClientTest, ConnectReadsOnlyAfterCnxnIsSent) {
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> connect_result;
  client_->Connect().Then([&](auto& result) { connect_result = std::move(result); });

  // Nothing is read while the CNXN's header and payload are being sent, so anything the device
  // still has queued from an earlier session stays queued until the device has received the CNXN.
  RunLoopUntil([&]() { return bulk_out_server_.queued_count() == 2; });
  frequest::Request header_req = bulk_out_server_.PopRequest();
  frequest::Request payload_req = bulk_out_server_.PopRequest();
  RunLoopUntilIdle();
  EXPECT_TRUE(bulk_in_server_.empty());
  CompleteOutRequest(std::move(header_req), sizeof(amessage));
  RunLoopUntilIdle();
  EXPECT_TRUE(bulk_in_server_.empty());

  // Once all of the CNXN has been sent, the client reads the device's answer.
  CompleteOutRequest(std::move(payload_req), 7);
  const std::string banner = "device::";
  CompleteNextReadWithVmo(
      MakeHeader(A_CNXN, A_VERSION, MAX_PAYLOAD, static_cast<uint32_t>(banner.size())), kVmoSize);
  CompleteNextReadWithVmo(ToBytes(banner), banner.size());
  RunLoopUntil([&]() { return connect_result.has_value(); });
  ASSERT_TRUE(connect_result->is_ok());
  EXPECT_EQ((*connect_result)->banner(), banner);
}

TEST_F(AdbClientTest, ConnectFailsWithoutReadingIfCnxnIsNotSent) {
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> connect_result;
  client_->Connect().Then([&](auto& result) { connect_result = std::move(result); });

  RunLoopUntil([&]() { return bulk_out_server_.queued_count() == 2; });
  frequest::Request header_req = bulk_out_server_.PopRequest();
  frequest::Request payload_req = bulk_out_server_.PopRequest();
  CompleteOutRequest(std::move(header_req), 0, ZX_ERR_IO);
  RunLoopUntil([&]() { return connect_result.has_value(); });
  ASSERT_TRUE(connect_result->is_error());
  ASSERT_TRUE(connect_result->error_value().is_domain_error());
  EXPECT_EQ(connect_result->error_value().domain_error(), ZX_ERR_IO);

  // The client doesn't start reading once the rest of the failed CNXN completes.
  CompleteOutRequest(std::move(payload_req), 7);
  RunLoopUntilIdle();
  EXPECT_TRUE(bulk_in_server_.empty());

  PerformHandshake();
}

TEST_F(AdbClientTest, ConnectFailsWithoutReadingIfBulkOutCompletionHasNoRequest) {
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> connect_result;
  client_->Connect().Then([&](auto& result) { connect_result = std::move(result); });

  RunLoopUntil([&]() { return bulk_out_server_.queued_count() == 2; });
  frequest::Request header_req = bulk_out_server_.PopRequest();
  (void)bulk_out_server_.PopRequest();
  CompleteOutRequest(std::move(header_req), sizeof(amessage));
  RunLoopUntilIdle();
  EXPECT_FALSE(connect_result.has_value());

  // The payload's completion comes back OK but without its request.
  std::vector<fendpoint::Completion> completions;
  completions.emplace_back(std::move(fendpoint::Completion().status(ZX_OK).transfer_size(7)));
  bulk_out_server_.CompleteBatch(std::move(completions));
  RunLoopUntil([&]() { return connect_result.has_value(); });
  ASSERT_TRUE(connect_result->is_error());
  ASSERT_TRUE(connect_result->error_value().is_domain_error());
  EXPECT_EQ(connect_result->error_value().domain_error(), ZX_ERR_IO);
  RunLoopUntilIdle();
  EXPECT_TRUE(bulk_in_server_.empty());

  // The lost request can't be put back, so Connect() fails instead of hanging until Setup().
  std::optional<fidl::Result<fuchsia_testing_adb::Client::Connect>> second_result;
  client_->Connect().Then([&](auto& result) { second_result = std::move(result); });
  RunLoopUntil([&]() { return second_result.has_value(); });
  ASSERT_TRUE(second_result->is_error());
  ASSERT_TRUE(second_result->error_value().is_domain_error());
  EXPECT_EQ(second_result->error_value().domain_error(), ZX_ERR_BAD_STATE);
  EXPECT_TRUE(bulk_out_server_.empty());
}

TEST_F(AdbClientTest, OpenStreamAndStopReadingStopsAtFirstWrite) {
  PerformHandshake();

  std::optional<fidl::Result<fuchsia_testing_adb::Client::OpenStreamAndStopReading>> stop_result;
  client_->OpenStreamAndStopReading({"shell:yes"}).Then([&](auto& result) {
    stop_result = std::move(result);
  });
  std::string open_payload;
  const amessage open_msg = PopOutPacketHeader(&open_payload);
  EXPECT_EQ(open_msg.command, static_cast<uint32_t>(A_OPEN));
  EXPECT_EQ(open_payload, std::string("shell:yes\0", 10));
  constexpr uint32_t kRemoteId = 8;
  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, open_msg.arg0, 0), kVmoSize);
  RunLoopUntilIdle();
  EXPECT_FALSE(stop_result.has_value());

  // The device starts writing to the stream. The client stops at the WRTE's header and drops the
  // rest of the transfer.
  std::vector<uint8_t> wrte = MakeHeader(A_WRTE, kRemoteId, open_msg.arg0, 2);
  wrte.insert(wrte.end(), {'y', '\n'});
  CompleteNextReadWithVmo(wrte, kVmoSize);
  RunLoopUntil([&]() { return stop_result.has_value(); });
  EXPECT_TRUE(stop_result->is_ok());

  // The client neither reads nor acknowledges anything else.
  RunLoopUntilIdle();
  EXPECT_TRUE(bulk_in_server_.empty());
  EXPECT_TRUE(bulk_out_server_.empty());

  // No stream can be opened until a new session starts.
  std::optional<fidl::Result<fuchsia_testing_adb::Client::ExecuteCommand>> exec_result;
  client_->ExecuteCommand({"echo"}).Then([&](auto& result) { exec_result = std::move(result); });
  std::optional<fidl::Result<fuchsia_testing_adb::Client::OpenStreamAndStopReading>> second_result;
  client_->OpenStreamAndStopReading({"shell:yes"}).Then([&](auto& result) {
    second_result = std::move(result);
  });
  RunLoopUntil([&]() { return exec_result.has_value() && second_result.has_value(); });
  ASSERT_TRUE(exec_result->is_error());
  ASSERT_TRUE(exec_result->error_value().is_domain_error());
  EXPECT_EQ(exec_result->error_value().domain_error(), ZX_ERR_BAD_STATE);
  ASSERT_TRUE(second_result->is_error());
  ASSERT_TRUE(second_result->error_value().is_domain_error());
  EXPECT_EQ(second_result->error_value().domain_error(), ZX_ERR_BAD_STATE);
  EXPECT_TRUE(bulk_out_server_.empty());

  PerformHandshake();
}

TEST_F(AdbClientTest, OpenStreamAndStopReadingFailsIfDeviceDoesNotWrite) {
  PerformHandshake();

  // The device rejects the stream.
  std::optional<fidl::Result<fuchsia_testing_adb::Client::OpenStreamAndStopReading>>
      rejected_result;
  client_->OpenStreamAndStopReading({"unsupported:"}).Then([&](auto& result) {
    rejected_result = std::move(result);
  });
  CompleteNextReadWithVmo(MakeHeader(A_CLSE, 0, PopOutPacketHeader().arg0, 0), kVmoSize);
  RunLoopUntil([&]() { return rejected_result.has_value(); });
  ASSERT_TRUE(rejected_result->is_error());
  ASSERT_TRUE(rejected_result->error_value().is_domain_error());
  EXPECT_EQ(rejected_result->error_value().domain_error(), ZX_ERR_NOT_SUPPORTED);

  // The device closes the stream without writing to it.
  std::optional<fidl::Result<fuchsia_testing_adb::Client::OpenStreamAndStopReading>> closed_result;
  client_->OpenStreamAndStopReading({"shell:true"}).Then([&](auto& result) {
    closed_result = std::move(result);
  });
  const uint32_t closed_local_id = PopOutPacketHeader().arg0;
  constexpr uint32_t kRemoteId = 9;
  CompleteNextReadWithVmo(MakeHeader(A_OKAY, kRemoteId, closed_local_id, 0), kVmoSize);
  CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemoteId, closed_local_id, 0), kVmoSize);
  RunLoopUntil([&]() { return closed_result.has_value(); });
  ASSERT_TRUE(closed_result->is_error());
  ASSERT_TRUE(closed_result->error_value().is_domain_error());
  EXPECT_EQ(closed_result->error_value().domain_error(), ZX_ERR_PEER_CLOSED);

  // The session goes on, and the next stream is read as usual.
  std::optional<fidl::Result<fuchsia_testing_adb::Client::ExecuteCommand>> exec_result;
  client_->ExecuteCommand({"echo hi"}).Then([&](auto& result) { exec_result = std::move(result); });
  const uint32_t local_id = PopOutPacketHeader().arg0;
  std::vector<uint8_t> wrte = MakeHeader(A_WRTE, kRemoteId, local_id, 3);
  wrte.insert(wrte.end(), {'h', 'i', '\n'});
  CompleteNextReadWithVmo(wrte, kVmoSize);
  EXPECT_EQ(PopOutPacketHeader().command, static_cast<uint32_t>(A_OKAY));
  CompleteNextReadWithVmo(MakeHeader(A_CLSE, kRemoteId, local_id, 0), kVmoSize);
  RunLoopUntil([&]() { return exec_result.has_value(); });
  ASSERT_TRUE(exec_result->is_ok());
  EXPECT_EQ((*exec_result)->output(), "hi\n");
}

}  // namespace
