// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <endian.h>
#include <fidl/fuchsia.hardware.bluetooth/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.peripheral/cpp/wire.h>
#include <lib/component/incoming/cpp/directory_watcher.h>
#include <lib/component/incoming/cpp/service.h>
#include <lib/usb-virtual-bus-launcher/usb-virtual-bus-launcher.h>
#include <lib/zx/time.h>

#include <cstdint>
#include <optional>
#include <vector>

#include <gtest/gtest.h>

#include "src/connectivity/bluetooth/hci/transport/usb/tests/fake_bt_usb_constants.h"
#include "src/lib/testing/predicates/status.h"

namespace bt_transport_usb {
namespace {

namespace fhbt = fuchsia_hardware_bluetooth;
namespace fperipheral = fuchsia_hardware_usb_peripheral;

class HciTransportEventHandler : public fidl::SyncEventHandler<fhbt::HciTransport> {
 public:
  void OnReceive(fidl::Event<fhbt::HciTransport::OnReceive>& event) override {
    switch (event.Which()) {
      case fhbt::ReceivedPacket::Tag::kEvent:
        events_.push_back(event.event().value());
        break;
      case fhbt::ReceivedPacket::Tag::kAcl:
        acls_.push_back(event.acl().value());
        break;
      default:
        ADD_FAILURE() << "Unexpected ReceivedPacket tag";
        break;
    }
  }

  void handle_unknown_event(fidl::UnknownEventMetadata<fhbt::HciTransport> metadata) override {
    ADD_FAILURE() << "Unexpected unknown HciTransport event";
  }

  std::vector<std::vector<uint8_t>>& events() { return events_; }
  std::vector<std::vector<uint8_t>>& acls() { return acls_; }

 private:
  std::vector<std::vector<uint8_t>> events_;
  std::vector<std::vector<uint8_t>> acls_;
};

class ScoEventHandler : public fidl::SyncEventHandler<fhbt::ScoConnection> {
 public:
  void OnReceive(fidl::Event<fhbt::ScoConnection::OnReceive>& event) override {
    packets_.push_back(event.packet());
  }

  void handle_unknown_event(fidl::UnknownEventMetadata<fhbt::ScoConnection> metadata) override {
    ADD_FAILURE() << "Unexpected unknown ScoConnection event";
  }

  std::vector<std::vector<uint8_t>>& packets() { return packets_; }

 private:
  std::vector<std::vector<uint8_t>> packets_;
};

class SnoopEventHandler : public fidl::SyncEventHandler<fhbt::Snoop> {
 public:
  struct ObservedPacket {
    fhbt::PacketDirection direction;
    fhbt::SnoopPacket packet;
  };

  explicit SnoopEventHandler(fidl::SyncClient<fhbt::Snoop>& client) : client_(client) {}

  void OnObservePacket(fidl::Event<fhbt::Snoop::OnObservePacket>& event) override {
    if (!event.sequence().has_value() || !event.direction().has_value() ||
        !event.packet().has_value()) {
      ADD_FAILURE() << "Snoop event missing required fields";
      return;
    }
    observed_.push_back(ObservedPacket{
        .direction = *event.direction(),
        .packet = *event.packet(),
    });
    fit::result<fidl::OneWayError> ack_res = client_->AcknowledgePackets({*event.sequence()});
    EXPECT_TRUE(ack_res.is_ok()) << ack_res.error_value().FormatDescription();
  }

  void OnDroppedPackets(fidl::Event<fhbt::Snoop::OnDroppedPackets>&) override {
    ADD_FAILURE() << "Unexpected dropped snoop packets";
  }

  void handle_unknown_event(fidl::UnknownEventMetadata<fhbt::Snoop> metadata) override {
    ADD_FAILURE() << "Unexpected unknown Snoop event";
  }

  std::vector<ObservedPacket>& observed() { return observed_; }

  void Clear() { observed_.clear(); }

  std::vector<std::vector<uint8_t>> Packets(fhbt::PacketDirection direction,
                                            fhbt::SnoopPacket::Tag tag) const {
    std::vector<std::vector<uint8_t>> matched;
    for (const auto& obs : observed_) {
      if (obs.direction != direction || obs.packet.Which() != tag) {
        continue;
      }
      switch (tag) {
        case fhbt::SnoopPacket::Tag::kEvent:
          matched.push_back(obs.packet.event().value());
          break;
        case fhbt::SnoopPacket::Tag::kCommand:
          matched.push_back(obs.packet.command().value());
          break;
        case fhbt::SnoopPacket::Tag::kAcl:
          matched.push_back(obs.packet.acl().value());
          break;
        case fhbt::SnoopPacket::Tag::kSco:
          matched.push_back(obs.packet.sco().value());
          break;
        case fhbt::SnoopPacket::Tag::kIso:
          matched.push_back(obs.packet.iso().value());
          break;
        default:
          ADD_FAILURE() << "Unexpected SnoopPacket tag";
          break;
      }
    }
    return matched;
  }

 private:
  fidl::SyncClient<fhbt::Snoop>& client_;
  std::vector<ObservedPacket> observed_;
};

class BtTransportUsbIntegrationTest : public ::testing::Test {
 protected:
  void SetUp() override {
    zx::result bus = usb_virtual::BusLauncher::Create({
        fuchsia_component_test::Capability::WithService(
            fuchsia_component_test::Service{{.name = fhbt::HciService::Name}}),
    });
    ASSERT_OK(bus);
    bus_ = std::move(bus.value());

    fperipheral::wire::FunctionDescriptor bt_desc{
        .interface_class = kBtUsbClass,
        .interface_subclass = kBtUsbSubclass,
        .interface_protocol = kBtUsbProtocol,
    };
    std::vector<fperipheral::wire::FunctionDescriptor> descs = {bt_desc};
    ASSERT_OK(bus_->SetupPeripheralDevice(
        {
            .bcd_usb = htole16(0x0200),
            .b_device_class = kBtUsbClass,
            .b_device_sub_class = kBtUsbSubclass,
            .b_device_protocol = kBtUsbProtocol,
            .b_max_packet_size0 = 64,
            .id_vendor = htole16(kTestVendorId),
            .id_product = htole16(kTestProductId),
            .bcd_device = htole16(0x0100),
            .b_num_configurations = 1,
        },
        {fidl::VectorView<fperipheral::wire::FunctionDescriptor>::FromExternal(descs)}));

    // Wait for bt-transport-usb's HciService instance, then open Snoop before HciTransport on the
    // same service-instance directory handle so Snoop binding completes before any HciTransport
    // packets are dispatched.
    component::SyncDirectoryWatcher service_watcher(bus_->GetExposedDir(), fhbt::HciService::Name);
    zx::result instance_name = service_watcher.GetNextEntry(false);
    ASSERT_OK(instance_name);

    zx::result service =
        component::OpenServiceAt<fhbt::HciService>(bus_->GetExposedDir(), *instance_name);
    ASSERT_OK(service);

    zx::result snoop_client = service->connect_snoop();
    ASSERT_OK(snoop_client);
    snoop_.Bind(std::move(*snoop_client));

    zx::result hci_client = service->connect_hci_transport();
    ASSERT_OK(hci_client);
    hci_.Bind(std::move(*hci_client));
  }

  void TearDown() override {
    hci_ = {};
    snoop_ = {};
    if (bus_.has_value()) {
      ASSERT_OK(bus_->ClearPeripheralDeviceFunctions());
      ASSERT_OK(bus_->Disable());
    }
  }

  usb_virtual::BusLauncher& bus() { return bus_.value(); }
  fidl::SyncClient<fhbt::HciTransport>& hci() { return hci_; }
  fidl::SyncClient<fhbt::Snoop>& snoop() { return snoop_; }

 private:
  std::optional<usb_virtual::BusLauncher> bus_;
  fidl::SyncClient<fhbt::HciTransport> hci_;
  fidl::SyncClient<fhbt::Snoop> snoop_;
};

TEST_F(BtTransportUsbIntegrationTest, HciCommandAndEventRoundTrip) {
  HciTransportEventHandler hci_handler;
  SnoopEventHandler snoop_handler(snoop());

  // Single-chunk HCI event response.
  const std::vector<uint8_t> kCmd1 = {0x03, 0x0C, 0x00};
  const std::vector<uint8_t> kExpectedEvent1 = {kSyntheticEventCode, 0x03, 0x03, 0x0C, 0x00};
  auto send_res = hci()->Send(fhbt::SentPacket::WithCommand(kCmd1));
  ASSERT_TRUE(send_res.is_ok()) << send_res.error_value().FormatDescription();

  ASSERT_TRUE(hci().HandleOneEvent(hci_handler).ok());
  ASSERT_EQ(hci_handler.events().size(), 1u);
  EXPECT_EQ(hci_handler.events()[0], kExpectedEvent1);

  // Split multi-chunk HCI event response (reassembled across 2 interrupt IN transfers).
  const std::vector<uint8_t> kCmd2 = {kSplitEventCommandOpcode, 0x01, 0xAA, 0xBB, 0xCC, 0xDD};
  const std::vector<uint8_t> kExpectedEvent2 = {
      kSyntheticEventCode, 0x06, kSplitEventCommandOpcode, 0x01, 0xAA, 0xBB, 0xCC, 0xDD,
  };
  send_res = hci()->Send(fhbt::SentPacket::WithCommand(kCmd2));
  ASSERT_TRUE(send_res.is_ok()) << send_res.error_value().FormatDescription();

  ASSERT_TRUE(hci().HandleOneEvent(hci_handler).ok());
  ASSERT_EQ(hci_handler.events().size(), 2u);
  EXPECT_EQ(hci_handler.events()[1], kExpectedEvent2);

  // Confirm Snoop observed both TX commands and both RX events.
  while (snoop_handler.observed().size() < 4u) {
    ASSERT_TRUE(snoop().HandleOneEvent(snoop_handler).ok());
  }
  EXPECT_EQ(snoop_handler.Packets(fhbt::PacketDirection::kHostToController,
                                  fhbt::SnoopPacket::Tag::kCommand),
            (std::vector<std::vector<uint8_t>>{kCmd1, kCmd2}));
  EXPECT_EQ(snoop_handler.Packets(fhbt::PacketDirection::kControllerToHost,
                                  fhbt::SnoopPacket::Tag::kEvent),
            (std::vector<std::vector<uint8_t>>{kExpectedEvent1, kExpectedEvent2}));
}

TEST_F(BtTransportUsbIntegrationTest, AclDataRoundTrip) {
  HciTransportEventHandler hci_handler;
  SnoopEventHandler snoop_handler(snoop());

  constexpr size_t kNumPackets = 12;
  std::vector<std::vector<uint8_t>> expected_packets;
  expected_packets.reserve(kNumPackets);
  for (size_t i = 0; i < kNumPackets; ++i) {
    // Exercise both small frames and multi-USB-packet frames (>512 bytes, <=1028 bytes).
    const size_t len = (i % 3 == 0) ? 600u : (16u + (i * 7u));
    std::vector<uint8_t> pkt(len);
    for (size_t j = 0; j < len; ++j) {
      pkt[j] = static_cast<uint8_t>(((i * 31u) + j) & 0xFFu);
    }
    expected_packets.push_back(pkt);

    auto send_res = hci()->Send(fhbt::SentPacket::WithAcl(pkt));
    ASSERT_TRUE(send_res.is_ok()) << send_res.error_value().FormatDescription();

    // Receive the echoed ACL frame and acknowledge snoop events periodically so we stay below
    // bt-transport-usb's kSeqNumMaxDiff (20) snoop drop threshold.
    while (hci_handler.acls().size() < i + 1) {
      ASSERT_TRUE(hci().HandleOneEvent(hci_handler).ok());
    }
    while (snoop_handler.observed().size() < (i + 1) * 2) {
      ASSERT_TRUE(snoop().HandleOneEvent(snoop_handler).ok());
    }
  }

  ASSERT_EQ(hci_handler.acls().size(), kNumPackets);
  for (size_t i = 0; i < kNumPackets; ++i) {
    EXPECT_EQ(hci_handler.acls()[i], expected_packets[i]);
  }
  EXPECT_EQ(
      snoop_handler.Packets(fhbt::PacketDirection::kHostToController, fhbt::SnoopPacket::Tag::kAcl),
      expected_packets);
  EXPECT_EQ(
      snoop_handler.Packets(fhbt::PacketDirection::kControllerToHost, fhbt::SnoopPacket::Tag::kAcl),
      expected_packets);
}

TEST_F(BtTransportUsbIntegrationTest, ScoRoundTripAndReconfigure) {
  HciTransportEventHandler hci_handler;
  SnoopEventHandler snoop_handler(snoop());
  auto run_sco_session = [&](fhbt::ScoEncoding encoding, fhbt::ScoSampleRate sample_rate,
                             uint8_t expected_alt, size_t count, uint8_t seed) {
    zx::result endpoints = fidl::CreateEndpoints<fhbt::ScoConnection>();
    ASSERT_OK(endpoints);

    fhbt::HciTransportConfigureScoRequest req;
    req.coding_format(fhbt::ScoCodingFormat::kCvsd);
    req.encoding(encoding);
    req.sample_rate(sample_rate);
    req.connection(std::move(endpoints->server));

    fit::result<fidl::OneWayError> cfg_res = hci()->ConfigureSco(std::move(req));
    ASSERT_TRUE(cfg_res.is_ok()) << cfg_res.error_value().FormatDescription();

    fidl::SyncClient<fhbt::ScoConnection> sco(std::move(endpoints->client));
    ScoEventHandler sco_handler;
    snoop_handler.Clear();

    std::vector<std::vector<uint8_t>> expected;
    expected.reserve(count);
    for (size_t i = 0; i < count; ++i) {
      // Valid HCI SCO packet: 2-byte handle + 1-byte payload length + payload.
      constexpr uint8_t kPayloadLen = 12;
      std::vector<uint8_t> pkt(3 + kPayloadLen);
      pkt[0] = static_cast<uint8_t>(seed + i);
      pkt[1] = 0x00;
      pkt[2] = kPayloadLen;
      for (size_t j = 0; j < kPayloadLen; ++j) {
        pkt[3 + j] = static_cast<uint8_t>(seed + (i * 13u) + j);
      }
      expected.push_back(pkt);

      auto send_res = sco->Send({pkt});
      ASSERT_TRUE(send_res.is_ok()) << send_res.error_value().FormatDescription();

      while (sco_handler.packets().size() < i + 1) {
        ASSERT_TRUE(sco.HandleOneEvent(sco_handler).ok());
      }
      while (snoop_handler.observed().size() < (i + 1) * 2) {
        ASSERT_TRUE(snoop().HandleOneEvent(snoop_handler).ok());
      }
    }

    ASSERT_EQ(sco_handler.packets().size(), count);
    for (size_t i = 0; i < count; ++i) {
      EXPECT_EQ(sco_handler.packets()[i], expected[i]);
    }
    EXPECT_EQ(snoop_handler.Packets(fhbt::PacketDirection::kHostToController,
                                    fhbt::SnoopPacket::Tag::kSco),
              expected);
    EXPECT_EQ(snoop_handler.Packets(fhbt::PacketDirection::kControllerToHost,
                                    fhbt::SnoopPacket::Tag::kSco),
              expected);

    // Query the fake peripheral over EP0 to confirm the expected SCO alternate setting is active.
    const size_t prev_events = hci_handler.events().size();
    const size_t prev_snoop = snoop_handler.observed().size();
    auto query_res = hci()->Send(fhbt::SentPacket::WithCommand({kGetScoAltSettingCommandOpcode}));
    ASSERT_TRUE(query_res.is_ok()) << query_res.error_value().FormatDescription();
    while (hci_handler.events().size() < prev_events + 1) {
      ASSERT_TRUE(hci().HandleOneEvent(hci_handler).ok());
    }
    while (snoop_handler.observed().size() < prev_snoop + 2) {
      ASSERT_TRUE(snoop().HandleOneEvent(snoop_handler).ok());
    }
    const std::vector<uint8_t> kExpectedAltEvent = {
        kSyntheticEventCode,
        0x02,
        kGetScoAltSettingCommandOpcode,
        expected_alt,
    };
    EXPECT_EQ(hci_handler.events().back(), kExpectedAltEvent);

    fit::result<fidl::OneWayError> stop_res = sco->Stop();
    ASSERT_TRUE(stop_res.is_ok()) << stop_res.error_value().FormatDescription();
    ASSERT_OK(
        sco.client_end().channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), nullptr));
  };

  // Session 1: alt setting 1 (CVSD, 8-bit, 8kHz).
  ASSERT_NO_FATAL_FAILURE(run_sco_session(fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8,
                                          /*expected_alt=*/1, 8, 0x10));

  // Session 2: alt setting 4 (CVSD, 16-bit, 16kHz) after clean Stop().
  ASSERT_NO_FATAL_FAILURE(run_sco_session(fhbt::ScoEncoding::kBits16, fhbt::ScoSampleRate::kKhz16,
                                          /*expected_alt=*/4, 4, 0x80));
}

TEST_F(BtTransportUsbIntegrationTest, DisconnectWhileActiveTearsDownCleanly) {
  zx::result endpoints = fidl::CreateEndpoints<fhbt::ScoConnection>();
  ASSERT_OK(endpoints);

  fhbt::HciTransportConfigureScoRequest req;
  req.coding_format(fhbt::ScoCodingFormat::kCvsd);
  req.encoding(fhbt::ScoEncoding::kBits8);
  req.sample_rate(fhbt::ScoSampleRate::kKhz8);
  req.connection(std::move(endpoints->server));
  ASSERT_TRUE(hci()->ConfigureSco(std::move(req)).is_ok());

  fidl::SyncClient<fhbt::ScoConnection> sco(std::move(endpoints->client));
  const std::vector<uint8_t> kAcl = {0x01, 0x02, 0x03, 0x04};
  ASSERT_TRUE(hci()->Send(fhbt::SentPacket::WithAcl(kAcl)).is_ok());

  const std::vector<uint8_t> kSco = {0x01, 0x00, 0x02, 0xAA, 0xBB};
  ASSERT_TRUE(sco->Send({kSco}).is_ok());

  // Unplug the virtual USB device while the virtual host and peripheral stay alive and all FIDL
  // sessions are active.
  ASSERT_OK(bus().Disconnect());

  // Confirm bt-transport-usb tears down and closes HciTransport, Snoop, and ScoConnection channels.
  ASSERT_OK(
      hci().client_end().channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), nullptr));
  ASSERT_OK(snoop().client_end().channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(),
                                                    nullptr));
  ASSERT_OK(
      sco.client_end().channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), nullptr));
}

}  // namespace
}  // namespace bt_transport_usb
