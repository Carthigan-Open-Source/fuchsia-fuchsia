// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <endian.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/zx/result.h>
#include <zircon/errors.h>

#include <algorithm>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <iterator>
#include <limits>
#include <mutex>
#include <optional>
#include <ranges>
#include <span>
#include <type_traits>
#include <utility>
#include <vector>

#include <gtest/gtest.h>
#include <usb/descriptors.h>
#include <usb/hid.h>
#include <usb/interface-list.h>

#include "src/lib/testing/predicates/status.h"

namespace usb_descriptors {
namespace {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

struct TestHidDescriptor {
  uint8_t b_length;
  uint8_t b_descriptor_type;
  uint16_t bcd_hid;
  uint8_t b_country_code;
  uint8_t b_num_descriptors;
} __attribute__((packed));

static_assert(sizeof(TestHidDescriptor) == 6);

struct AltHsConfig {
  usb_interface_info_descriptor_t interface;
  usb_endpoint_info_descriptor_t ep1;
  usb_endpoint_info_descriptor_t ep2;
  TestHidDescriptor hid_descriptor;
  usb_interface_info_descriptor_t alt_interface;
} __attribute__((packed));

struct AltSsConfig {
  usb_interface_info_descriptor_t interface;
  usb_endpoint_info_descriptor_t ep1;
  usb_ss_ep_comp_descriptor_info_t ss_companion1;
  usb_endpoint_info_descriptor_t ep2;
  usb_ss_ep_comp_descriptor_info_t ss_companion2;
  usb_interface_info_descriptor_t alt_interface;
} __attribute__((packed));

struct SsIsochConfig {
  usb_interface_info_descriptor_t interface;
  usb_endpoint_info_descriptor_t ep;
  usb_ss_ep_comp_descriptor_info_t ss_comp;
  usb_ss_isoch_ep_comp_descriptor_t ss_isoch_comp;
} __attribute__((packed));

struct ReversedSsIsochConfig {
  usb_interface_info_descriptor_t interface;
  usb_endpoint_info_descriptor_t ep;
  usb_ss_isoch_ep_comp_descriptor_t ss_isoch_comp;
  usb_ss_ep_comp_descriptor_info_t ss_comp;
} __attribute__((packed));

struct AssocConfig {
  usb_interface_assoc_descriptor_t association;
  usb_interface_info_descriptor_t interface1;
  usb_endpoint_info_descriptor_t ep1;
  usb_endpoint_info_descriptor_t ep2;
  TestHidDescriptor hid_descriptor;
  usb_interface_info_descriptor_t alt_interface1;
  usb_interface_info_descriptor_t interface2;
  usb_endpoint_info_descriptor_t ep3;
  usb_interface_info_descriptor_t alt_interface2;
  usb_interface_info_descriptor_t interface3;
} __attribute__((packed));

template <typename T>
  requires(std::is_trivially_copyable_v<T> && alignof(T) == 1)
std::vector<uint8_t> ToBytes(const T& value) {
  const auto* bytes = reinterpret_cast<const uint8_t*>(&value);
  return std::vector<uint8_t>(bytes, bytes + sizeof(T));
}

template <typename T>
  requires(std::is_trivially_copyable_v<T> && alignof(T) == 1)
void AppendStruct(std::vector<uint8_t>& out, const T& value) {
  const auto* bytes = reinterpret_cast<const uint8_t*>(&value);
  out.insert(out.end(), bytes, bytes + sizeof(T));
}

constexpr usb_interface_info_descriptor_t MakeInterface(uint8_t number, uint8_t alt_setting = 0,
                                                        uint8_t num_endpoints = 0, uint8_t cls = 8,
                                                        uint8_t sub_cls = 6, uint8_t proto = 80) {
  return usb_interface_info_descriptor_t{
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = number,
      .b_alternate_setting = alt_setting,
      .b_num_endpoints = num_endpoints,
      .b_interface_class = cls,
      .b_interface_sub_class = sub_cls,
      .b_interface_protocol = proto,
      .i_interface = 0,
  };
}

constexpr usb_endpoint_info_descriptor_t MakeEndpoint(uint8_t address,
                                                      fdescriptor::EndpointType type,
                                                      uint16_t max_packet = 1024,
                                                      uint8_t interval = 0) {
  return usb_endpoint_info_descriptor_t{
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = address,
      .bm_attributes = fidl::ToUnderlying(type),
      .w_max_packet_size = max_packet,
      .b_interval = interval,
  };
}

constexpr usb_ss_ep_comp_descriptor_info_t MakeSsEpComp(uint8_t max_burst = 3,
                                                        uint8_t attributes = 0,
                                                        uint16_t bytes_per_interval = 0) {
  return usb_ss_ep_comp_descriptor_info_t{
      .b_length = sizeof(usb_ss_ep_comp_descriptor_info_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
      .b_max_burst = max_burst,
      .bm_attributes = attributes,
      .w_bytes_per_interval = bytes_per_interval,
  };
}

constexpr usb_ss_isoch_ep_comp_descriptor_t MakeSsIsochEpComp(uint32_t bytes_per_interval = 3072) {
  return usb_ss_isoch_ep_comp_descriptor_t{
      .b_length = sizeof(usb_ss_isoch_ep_comp_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsIsochEpCompanion),
      .w_reserved = 0,
      .dw_bytes_per_interval = bytes_per_interval,
  };
}

constexpr usb_interface_assoc_descriptor_t MakeIad(uint8_t first_interface, uint8_t interface_count,
                                                   uint8_t function_class = 1,
                                                   uint8_t function_sub_class = 1,
                                                   uint8_t function_protocol = 1,
                                                   uint8_t i_function = 1) {
  return usb_interface_assoc_descriptor_t{
      .b_length = sizeof(usb_interface_assoc_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
      .b_first_interface = first_interface,
      .b_interface_count = interface_count,
      .b_function_class = function_class,
      .b_function_sub_class = function_sub_class,
      .b_function_protocol = function_protocol,
      .i_function = i_function,
  };
}

constexpr TestHidDescriptor kTestHidDescriptor = {
    .b_length = sizeof(TestHidDescriptor),
    .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kHid),
    .bcd_hid = 0x0111,
    .b_country_code = 0,
    .b_num_descriptors = 1,
};

constexpr AltHsConfig kTestHsConfig = {
    .interface = MakeInterface(/*number=*/0, /*alt_setting=*/0, /*num_endpoints=*/2),
    .ep1 = MakeEndpoint(0x81, fdescriptor::EndpointType::kBulk),
    .ep2 = MakeEndpoint(0x02, fdescriptor::EndpointType::kBulk),
    .hid_descriptor = kTestHidDescriptor,
    .alt_interface = MakeInterface(/*number=*/0, /*alt_setting=*/1, /*num_endpoints=*/2),
};

constexpr AltSsConfig kTestSsConfig = {
    .interface = MakeInterface(/*number=*/0, /*alt_setting=*/0, /*num_endpoints=*/2),
    .ep1 = MakeEndpoint(0x81, fdescriptor::EndpointType::kBulk),
    .ss_companion1 = MakeSsEpComp(/*max_burst=*/3),
    .ep2 = MakeEndpoint(0x02, fdescriptor::EndpointType::kBulk),
    .ss_companion2 = MakeSsEpComp(/*max_burst=*/5),
    .alt_interface = MakeInterface(/*number=*/0, /*alt_setting=*/1, /*num_endpoints=*/2),
};

constexpr SsIsochConfig kTestSsIsochConfig = {
    .interface = MakeInterface(/*number=*/0, /*alt_setting=*/0, /*num_endpoints=*/1, 0, 0, 0),
    .ep = MakeEndpoint(0x81, fdescriptor::EndpointType::kIsochronous, /*max_packet=*/1024,
                       /*interval=*/1),
    .ss_comp = MakeSsEpComp(/*max_burst=*/3, /*attributes=*/0, /*bytes_per_interval=*/1024),
    .ss_isoch_comp = MakeSsIsochEpComp(/*bytes_per_interval=*/3072),
};

constexpr ReversedSsIsochConfig kTestReversedSsIsochConfig = {
    .interface = kTestSsIsochConfig.interface,
    .ep = kTestSsIsochConfig.ep,
    .ss_isoch_comp = kTestSsIsochConfig.ss_isoch_comp,
    .ss_comp = kTestSsIsochConfig.ss_comp,
};

constexpr AssocConfig kTestAssocConfig = {
    .association = MakeIad(/*first_interface=*/0, /*interface_count=*/2),
    .interface1 = MakeInterface(/*number=*/0, /*alt_setting=*/0, /*num_endpoints=*/2),
    .ep1 = MakeEndpoint(0x81, fdescriptor::EndpointType::kBulk),
    .ep2 = MakeEndpoint(0x02, fdescriptor::EndpointType::kBulk),
    .hid_descriptor = kTestHidDescriptor,
    .alt_interface1 = MakeInterface(/*number=*/0, /*alt_setting=*/1, /*num_endpoints=*/2),
    .interface2 = MakeInterface(/*number=*/1, /*alt_setting=*/0, /*num_endpoints=*/1),
    .ep3 = MakeEndpoint(0x81, fdescriptor::EndpointType::kBulk),
    .alt_interface2 = MakeInterface(/*number=*/1, /*alt_setting=*/1, /*num_endpoints=*/0),
    .interface3 = MakeInterface(/*number=*/2, /*alt_setting=*/0, /*num_endpoints=*/0),
};

// Real USB HID keyboard descriptor bytes: interface (9) + HID descriptor (9) + interrupt IN ep (7).
constexpr uint8_t kBinaryHidKeyboardDescriptor[] = {
    9, 4, 1, 0, 1, 3, 0, 0, 0, 9, 33, 16, 1, 0, 1, 34, 106, 0, 7, 5, 130, 3, 8, 0, 48,
};

void ExpectBytesEq(const void* expected, const void* actual, size_t size) {
  if (size > 0) {
    ASSERT_NE(expected, nullptr);
    ASSERT_NE(actual, nullptr);
  }
  const auto* exp_bytes = static_cast<const uint8_t*>(expected);
  const auto* act_bytes = static_cast<const uint8_t*>(actual);
  EXPECT_EQ(std::vector<uint8_t>(exp_bytes, exp_bytes + size),
            std::vector<uint8_t>(act_bytes, act_bytes + size));
}

void ExpectInterfaceEq(const usb_interface_info_descriptor_t& expected,
                       const usb_interface_info_descriptor_t* actual) {
  ASSERT_NE(actual, nullptr);
  ExpectBytesEq(&expected, actual, sizeof(expected));
}

void ExpectAssocEq(const usb_interface_assoc_descriptor_t& expected,
                   const usb_interface_assoc_descriptor_t* actual) {
  ASSERT_NE(actual, nullptr);
  ExpectBytesEq(&expected, actual, sizeof(expected));
}

void ExpectEndpointEq(const usb_endpoint_info_descriptor_t& expected,
                      const usb_endpoint_info_descriptor_t* actual) {
  ASSERT_NE(actual, nullptr);
  ExpectBytesEq(&expected, actual, sizeof(expected));
}

void ExpectSsEpCompEq(const usb_ss_ep_comp_descriptor_info_t& expected,
                      const usb_ss_ep_comp_descriptor_info_t* actual) {
  ASSERT_NE(actual, nullptr);
  ExpectBytesEq(&expected, actual, sizeof(expected));
}

void ExpectSsIsochEpCompEq(const usb_ss_isoch_ep_comp_descriptor_t& expected,
                           const usb_ss_isoch_ep_comp_descriptor_t* actual) {
  ASSERT_NE(actual, nullptr);
  ExpectBytesEq(&expected, actual, sizeof(expected));
}

void ExpectHeaderEq(const usb_descriptor_header_t* expected,
                    const usb_descriptor_header_t* actual) {
  ASSERT_NE(expected, nullptr);
  ASSERT_NE(actual, nullptr);
  ExpectBytesEq(expected, actual, sizeof(*expected));
}

class FakeUsbServer : public fidl::Server<fuchsia_hardware_usb::Usb> {
 public:
  void SetDescriptors(std::vector<uint8_t> descriptors) {
    std::lock_guard lock(mutex_);
    error_.reset();
    descriptors_ = std::move(descriptors);
  }

  template <typename T>
    requires(std::is_trivially_copyable_v<T> && alignof(T) == 1)
  void SetDescriptorsFrom(const T& value) {
    SetDescriptors(ToBytes(value));
  }

  void SetError(zx_status_t status) {
    std::lock_guard lock(mutex_);
    error_ = status;
  }

  size_t get_descriptors_calls() const {
    return get_descriptors_calls_.load(std::memory_order_acquire);
  }

  void GetDescriptors(GetDescriptorsCompleter::Sync& completer) override {
    get_descriptors_calls_.fetch_add(1, std::memory_order_acq_rel);
    std::optional<zx_status_t> err;
    std::vector<uint8_t> descriptors;
    {
      std::lock_guard lock(mutex_);
      err = error_;
      if (!err.has_value()) {
        descriptors = descriptors_;
      }
    }
    if (err.has_value()) {
      completer.Reply(fit::as_error(*err));
      return;
    }
    completer.Reply(fit::ok(
        fuchsia_hardware_usb::UsbGetDescriptorsResponse{{.descriptors = std::move(descriptors)}}));
  }

  void ConnectToEndpoint(ConnectToEndpointRequest& request,
                         ConnectToEndpointCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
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
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void GetStringDescriptor(GetStringDescriptorRequest& request,
                           GetStringDescriptorCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void GetConfiguration(GetConfigurationCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void SetConfiguration(SetConfigurationRequest& request,
                        SetConfigurationCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void ControlTransfer(ControlTransferRequest& request,
                       ControlTransferCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void EnableEndpoint(EnableEndpointRequest& request,
                      EnableEndpointCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void ResetEndpoint(ResetEndpointRequest& request,
                     ResetEndpointCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void GetCurrentFrame(GetCurrentFrameCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void GetMaxTransferSize(GetMaxTransferSizeRequest& request,
                          GetMaxTransferSizeCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_hardware_usb::Usb> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

 private:
  std::atomic<size_t> get_descriptors_calls_{0};
  mutable std::mutex mutex_;
  std::optional<zx_status_t> error_;
  std::vector<uint8_t> descriptors_;
};

class InterfaceListTest : public ::testing::Test {
 protected:
  void SetUp() override {
    ASSERT_OK(loop_.StartThread("fake-usb-server"));
    client_ = BindClient();
    ASSERT_TRUE(client_.is_valid());
  }

  void TearDown() override {
    client_.reset();
    loop_.Shutdown();
  }

  fidl::ClientEnd<fuchsia_hardware_usb::Usb> BindClient() {
    zx::result endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb::Usb>();
    EXPECT_OK(endpoints);
    if (endpoints.is_error()) {
      return {};
    }
    fidl::BindServer(loop_.dispatcher(), std::move(endpoints->server), &server_);
    return std::move(endpoints->client);
  }

  // Declared before |loop_| so |loop_| always shuts down before |server_| is destroyed.
  FakeUsbServer server_;
  async::Loop loop_{&kAsyncLoopConfigNeverAttachToThread};
  fidl::ClientEnd<fuchsia_hardware_usb::Usb> client_;
};

TEST_F(InterfaceListTest, CreateWithClientTypes) {
  server_.SetDescriptorsFrom(kTestHsConfig);

  // 1. fidl::ClientEnd::borrow().
  zx::result list_from_borrow = InterfaceList::Create(client_.borrow(), /*skip_alt=*/true);
  ASSERT_OK(list_from_borrow);
  EXPECT_EQ(server_.get_descriptors_calls(), 1u);
  EXPECT_FALSE(list_from_borrow->descriptors().empty());
  EXPECT_EQ(list_from_borrow->descriptors().size(), sizeof(kTestHsConfig));
  ExpectBytesEq(&kTestHsConfig, list_from_borrow->descriptors().data(), sizeof(kTestHsConfig));
  ASSERT_EQ(std::distance(list_from_borrow->begin(), list_from_borrow->end()), 1);
  ExpectInterfaceEq(kTestHsConfig.interface, list_from_borrow->begin()->descriptor());

  // 2. fidl::SyncClient::client_end().
  fidl::SyncClient<fuchsia_hardware_usb::Usb> sync_client(BindClient());
  ASSERT_TRUE(sync_client.is_valid());
  zx::result list_from_sync = InterfaceList::Create(sync_client.client_end(), /*skip_alt=*/false);
  ASSERT_OK(list_from_sync);
  EXPECT_EQ(server_.get_descriptors_calls(), 2u);
  EXPECT_EQ(std::distance(list_from_sync->begin(), list_from_sync->end()), 2);

  // 3. fidl::WireSyncClient::client_end().
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb> wire_client(BindClient());
  ASSERT_TRUE(wire_client.is_valid());
  zx::result list_from_wire = InterfaceList::Create(wire_client.client_end(), /*skip_alt=*/true);
  ASSERT_OK(list_from_wire);
  EXPECT_EQ(server_.get_descriptors_calls(), 3u);
  ASSERT_EQ(std::distance(list_from_wire->begin(), list_from_wire->end()), 1);
  ExpectInterfaceEq(kTestHsConfig.interface, list_from_wire->begin()->descriptor());
}

TEST_F(InterfaceListTest, HighSpeedSkipAltIterationAndAccessors) {
  server_.SetDescriptorsFrom(kTestHsConfig);
  zx::result list = InterfaceList::Create(client_.borrow(), /*skip_alt=*/true);
  ASSERT_OK(list);

  EXPECT_FALSE(list->descriptors().empty());
  ASSERT_EQ(list->descriptors().size(), sizeof(kTestHsConfig));
  ExpectBytesEq(list->descriptors().data(), &kTestHsConfig, sizeof(kTestHsConfig));

  // Range-for iteration.
  size_t count = 0;
  for (const auto& iface : *list) {
    ExpectInterfaceEq(kTestHsConfig.interface, iface.descriptor());
    EXPECT_EQ(iface.association(), nullptr);
    count++;
  }
  EXPECT_EQ(count, 1u);

  // operator*, operator->, .get(), pre-increment, and post-increment.
  auto it = list->begin();
  ASSERT_NE(it, list->end());
  ExpectInterfaceEq(kTestHsConfig.interface, (*it).descriptor());
  ExpectInterfaceEq(kTestHsConfig.interface, it->descriptor());
  ExpectInterfaceEq(kTestHsConfig.interface, it.get()->descriptor());

  auto post = it++;
  ASSERT_NE(post, list->end());
  ExpectInterfaceEq(kTestHsConfig.interface, post->descriptor());
  EXPECT_EQ(it, list->end());

  // cbegin/cend and pre-increment.
  auto cit = list->cbegin();
  ASSERT_NE(cit, list->cend());
  ExpectInterfaceEq(kTestHsConfig.interface, cit->descriptor());
  ++cit;
  EXPECT_EQ(cit, list->cend());

  // STL input_iterator and C++20 range algorithms (sized_range must be false so distance counts
  // interfaces rather than raw descriptor bytes).
  static_assert(!std::ranges::sized_range<InterfaceList>);
  static_assert(!std::ranges::sized_range<UnownedInterfaceList>);
  EXPECT_EQ(std::distance(list->begin(), list->end()), 1);
  EXPECT_EQ(std::ranges::distance(*list), 1);
  auto found = std::find_if(list->begin(), list->end(), [](const Interface& iface) {
    return iface.descriptor()->b_interface_class == 8;
  });
  ASSERT_NE(found, list->end());
  ExpectInterfaceEq(kTestHsConfig.interface, found->descriptor());

  // as_unowned() returns a non-owning view over the same backing buffer.
  UnownedInterfaceList unowned = list->as_unowned();
  EXPECT_EQ(unowned.descriptors().data(), list->descriptors().data());
  EXPECT_EQ(unowned.descriptors().size(), list->descriptors().size());
  ASSERT_EQ(std::distance(unowned.begin(), unowned.end()), 1);
  EXPECT_EQ(unowned.begin()->descriptor(), list->begin()->descriptor());
}

TEST_F(InterfaceListTest, HighSpeedIncludeAltIterationAndMultiPassSemantics) {
  server_.SetDescriptorsFrom(kTestHsConfig);
  zx::result list = InterfaceList::Create(client_.borrow(), /*skip_alt=*/false);
  ASSERT_OK(list);

  const usb_interface_info_descriptor_t expected[] = {
      kTestHsConfig.interface,
      kTestHsConfig.alt_interface,
  };

  size_t count = 0;
  for (const auto& iface : *list) {
    ASSERT_LT(count, std::size(expected));
    ExpectInterfaceEq(expected[count++], iface.descriptor());
  }
  EXPECT_EQ(count, std::size(expected));

  // Verify copyable input_iterator multi-pass: advancing a copied iterator does not affect the
  // original.
  auto first = list->cbegin();
  auto second = first;
  ASSERT_NE(first, list->cend());
  auto prev = second++;
  EXPECT_EQ(prev, first);
  ASSERT_NE(second, list->cend());
  ExpectInterfaceEq(kTestHsConfig.interface, first->descriptor());
  ExpectInterfaceEq(kTestHsConfig.alt_interface, second->descriptor());
  EXPECT_EQ(++second, list->cend());

  EXPECT_EQ(std::distance(list->begin(), list->end()), 2);
  auto alt = std::find_if(list->begin(), list->end(), [](const Interface& iface) {
    return iface.descriptor()->b_alternate_setting == 1;
  });
  ASSERT_NE(alt, list->end());
  ExpectInterfaceEq(kTestHsConfig.alt_interface, alt->descriptor());
}

TEST_F(InterfaceListTest, HighSpeedEndpointListAndDescriptorList) {
  server_.SetDescriptorsFrom(kTestHsConfig);
  zx::result list = InterfaceList::Create(client_.borrow(), /*skip_alt=*/true);
  ASSERT_OK(list);
  ASSERT_NE(list->begin(), list->end());

  const auto iface_it = list->begin();
  const Interface& iface = *iface_it;

  // EndpointList: range-for, begin/end, cbegin/cend, operator*, operator->, pre/post++, STL.
  const EndpointList ep_list = iface.GetEndpointList();
  EXPECT_EQ(ep_list.descriptor(), iface.descriptor());
  const usb_endpoint_info_descriptor_t expected_eps[] = {kTestHsConfig.ep1, kTestHsConfig.ep2};

  size_t ep_count = 0;
  for (const auto& ep : ep_list) {
    ASSERT_LT(ep_count, std::size(expected_eps));
    ExpectEndpointEq(expected_eps[ep_count++], ep.descriptor());
    EXPECT_FALSE(ep.has_companion());
    EXPECT_FALSE(ep.ss_companion().has_value());
    EXPECT_FALSE(ep.ss_isoch_companion().has_value());
  }
  EXPECT_EQ(ep_count, std::size(expected_eps));

  auto ep_it = ep_list.cbegin();
  ASSERT_NE(ep_it, ep_list.cend());
  ExpectEndpointEq(kTestHsConfig.ep1, (*ep_it).descriptor());
  ExpectEndpointEq(kTestHsConfig.ep1, ep_it->descriptor());
  auto ep_prev = ep_it++;
  ExpectEndpointEq(kTestHsConfig.ep1, ep_prev->descriptor());
  ASSERT_NE(ep_it, ep_list.cend());
  ExpectEndpointEq(kTestHsConfig.ep2, ep_it->descriptor());
  EXPECT_EQ(++ep_it, ep_list.cend());

  EXPECT_EQ(std::distance(ep_list.begin(), ep_list.end()), 2);
  auto out_ep = std::find_if(ep_list.begin(), ep_list.end(),
                             [](const Endpoint& ep) { return usb_ep_is_out(ep.descriptor()); });
  ASSERT_NE(out_ep, ep_list.end());
  ExpectEndpointEq(kTestHsConfig.ep2, out_ep->descriptor());

  // DescriptorList: range-for, begin/end, cbegin/cend, operator*, operator->, .header(), STL.
  const DescriptorList desc_list = iface.GetDescriptorList();
  EXPECT_EQ(desc_list.descriptor(), iface.descriptor());
  const usb_descriptor_header_t* expected_headers[] = {
      reinterpret_cast<const usb_descriptor_header_t*>(&kTestHsConfig.ep1),
      reinterpret_cast<const usb_descriptor_header_t*>(&kTestHsConfig.ep2),
      reinterpret_cast<const usb_descriptor_header_t*>(&kTestHsConfig.hid_descriptor),
  };

  size_t desc_count = 0;
  for (const auto& desc : desc_list) {
    ASSERT_LT(desc_count, std::size(expected_headers));
    ExpectHeaderEq(expected_headers[desc_count++], &desc);
  }
  EXPECT_EQ(desc_count, std::size(expected_headers));

  auto desc_it = desc_list.cbegin();
  ASSERT_NE(desc_it, desc_list.cend());
  ExpectHeaderEq(expected_headers[0], desc_it.header());
  ExpectHeaderEq(expected_headers[0], &(*desc_it));
  EXPECT_EQ(desc_it->b_descriptor_type, fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint));
  auto desc_prev = desc_it++;
  ExpectHeaderEq(expected_headers[0], desc_prev.header());
  ASSERT_NE(desc_it, desc_list.cend());
  ExpectHeaderEq(expected_headers[1], desc_it.header());
  ++desc_it;
  ASSERT_NE(desc_it, desc_list.cend());
  ExpectHeaderEq(expected_headers[2], desc_it.header());
  EXPECT_EQ(++desc_it, desc_list.cend());

  EXPECT_EQ(std::distance(desc_list.begin(), desc_list.end()), 3);
  auto hid_it =
      std::find_if(desc_list.begin(), desc_list.end(), [](const usb_descriptor_header_t& hdr) {
        return hdr.b_descriptor_type == fdescriptor::DescriptorType::kHid;
      });
  ASSERT_NE(hid_it, desc_list.end());
  ExpectHeaderEq(expected_headers[2], hid_it.header());
}

TEST_F(InterfaceListTest, SuperSpeedEndpointsWithCompanions) {
  server_.SetDescriptorsFrom(kTestSsConfig);
  zx::result list = InterfaceList::Create(client_.borrow(), /*skip_alt=*/true);
  ASSERT_OK(list);

  const Endpoint expected[] = {
      Endpoint(&kTestSsConfig.ep1, &kTestSsConfig.ss_companion1),
      Endpoint(&kTestSsConfig.ep2, &kTestSsConfig.ss_companion2),
  };

  size_t iface_count = 0;
  for (const auto& iface : *list) {
    iface_count++;
    size_t ep_count = 0;
    for (auto ep = iface.GetEndpointList().cbegin(); ep != iface.GetEndpointList().cend(); ++ep) {
      ASSERT_LT(ep_count, std::size(expected));
      ExpectEndpointEq(*expected[ep_count].descriptor(), ep->descriptor());
      ASSERT_TRUE(ep->has_companion());
      ASSERT_TRUE(ep->ss_companion().has_value());
      ExpectSsEpCompEq(*expected[ep_count].ss_companion().value(), ep->ss_companion().value());
      EXPECT_FALSE(ep->ss_isoch_companion().has_value());
      ep_count++;
    }
    EXPECT_EQ(ep_count, std::size(expected));
  }
  EXPECT_EQ(iface_count, 1u);
}

TEST_F(InterfaceListTest, SuperSpeedPlusIsochCompanionsNormalAndReversedOrder) {
  // Normal order: ss_comp followed by ss_isoch_comp.
  server_.SetDescriptorsFrom(kTestSsIsochConfig);
  zx::result normal = InterfaceList::Create(client_.borrow(), /*skip_alt=*/true);
  ASSERT_OK(normal);

  size_t count = 0;
  for (const auto& iface : *normal) {
    for (const auto& ep : iface.GetEndpointList()) {
      count++;
      ExpectEndpointEq(kTestSsIsochConfig.ep, ep.descriptor());
      ASSERT_TRUE(ep.has_companion());
      ASSERT_TRUE(ep.ss_companion().has_value());
      ExpectSsEpCompEq(kTestSsIsochConfig.ss_comp, ep.ss_companion().value());
      ASSERT_TRUE(ep.ss_isoch_companion().has_value());
      ExpectSsIsochEpCompEq(kTestSsIsochConfig.ss_isoch_comp, ep.ss_isoch_companion().value());
    }
  }
  EXPECT_EQ(count, 1u);

  // Reversed order: ss_isoch_comp followed by ss_comp.
  server_.SetDescriptorsFrom(kTestReversedSsIsochConfig);
  zx::result reversed = InterfaceList::Create(client_.borrow(), /*skip_alt=*/true);
  ASSERT_OK(reversed);

  count = 0;
  for (const auto& iface : *reversed) {
    for (const auto& ep : iface.GetEndpointList()) {
      count++;
      ExpectEndpointEq(kTestReversedSsIsochConfig.ep, ep.descriptor());
      ASSERT_TRUE(ep.has_companion());
      ASSERT_TRUE(ep.ss_companion().has_value());
      ExpectSsEpCompEq(kTestReversedSsIsochConfig.ss_comp, ep.ss_companion().value());
      ASSERT_TRUE(ep.ss_isoch_companion().has_value());
      ExpectSsIsochEpCompEq(kTestReversedSsIsochConfig.ss_isoch_comp,
                            ep.ss_isoch_companion().value());
    }
  }
  EXPECT_EQ(count, 1u);
}

TEST(InterfaceListUnitTest, NonIsochBulkEndpointSkipsSsIsochCompanion) {
  const auto intf = MakeInterface(/*number=*/0, /*alt_setting=*/0, /*num_endpoints=*/2);
  const auto bulk_ep = MakeEndpoint(0x81, fdescriptor::EndpointType::kBulk);
  const auto ss_comp = MakeSsEpComp(/*max_burst=*/4);
  const auto ss_isoch_comp = MakeSsIsochEpComp(/*bytes_per_interval=*/4096);
  const auto second_ep = MakeEndpoint(0x02, fdescriptor::EndpointType::kBulk);

  std::vector<uint8_t> buf;
  AppendStruct(buf, intf);
  AppendStruct(buf, bulk_ep);
  AppendStruct(buf, ss_comp);
  AppendStruct(buf, ss_isoch_comp);
  AppendStruct(buf, second_ep);

  UnownedInterfaceList list(buf, /*skip_alt=*/true);
  ASSERT_EQ(std::distance(list.begin(), list.end()), 1);

  std::vector<Endpoint> eps;
  for (const auto& ep : list.begin()->GetEndpointList()) {
    eps.push_back(ep);
  }
  ASSERT_EQ(eps.size(), 2u);

  ExpectEndpointEq(bulk_ep, eps[0].descriptor());
  EXPECT_TRUE(eps[0].has_companion());
  ASSERT_TRUE(eps[0].ss_companion().has_value());
  ExpectSsEpCompEq(ss_comp, eps[0].ss_companion().value());
  EXPECT_FALSE(eps[0].ss_isoch_companion().has_value());

  ExpectEndpointEq(second_ep, eps[1].descriptor());
  EXPECT_FALSE(eps[1].has_companion());
  EXPECT_FALSE(eps[1].ss_companion().has_value());
  EXPECT_FALSE(eps[1].ss_isoch_companion().has_value());
}

TEST(InterfaceListUnitTest, DuplicateCompanionsDoNotLoopOrOverwrite) {
  const auto intf = MakeInterface(/*number=*/0, /*alt_setting=*/0, /*num_endpoints=*/3);
  const auto bulk_ep = MakeEndpoint(0x81, fdescriptor::EndpointType::kBulk);
  const auto first_ss_comp = MakeSsEpComp(/*max_burst=*/3);
  const auto dup_ss_comp = MakeSsEpComp(/*max_burst=*/9);
  const auto isoch_ep = MakeEndpoint(0x82, fdescriptor::EndpointType::kIsochronous, 1024, 1);
  const auto first_isoch_comp = MakeSsIsochEpComp(/*bytes_per_interval=*/3072);
  const auto dup_isoch_comp = MakeSsIsochEpComp(/*bytes_per_interval=*/6144);
  const auto trailing_ep = MakeEndpoint(0x03, fdescriptor::EndpointType::kInterrupt, 64, 1);

  std::vector<uint8_t> buf;
  AppendStruct(buf, intf);
  AppendStruct(buf, bulk_ep);
  AppendStruct(buf, first_ss_comp);
  AppendStruct(buf, dup_ss_comp);
  AppendStruct(buf, isoch_ep);
  AppendStruct(buf, first_isoch_comp);
  AppendStruct(buf, dup_isoch_comp);
  AppendStruct(buf, trailing_ep);

  UnownedInterfaceList list(buf, /*skip_alt=*/true);
  ASSERT_EQ(std::distance(list.begin(), list.end()), 1);

  std::vector<Endpoint> eps;
  for (const auto& ep : list.begin()->GetEndpointList()) {
    eps.push_back(ep);
  }
  ASSERT_EQ(eps.size(), 3u);

  // First endpoint keeps first_ss_comp (not overwritten by dup_ss_comp).
  ExpectEndpointEq(bulk_ep, eps[0].descriptor());
  ASSERT_TRUE(eps[0].ss_companion().has_value());
  ExpectSsEpCompEq(first_ss_comp, eps[0].ss_companion().value());
  EXPECT_FALSE(eps[0].ss_isoch_companion().has_value());

  // Second endpoint keeps first_isoch_comp (not overwritten by dup_isoch_comp).
  ExpectEndpointEq(isoch_ep, eps[1].descriptor());
  EXPECT_FALSE(eps[1].has_companion());
  ASSERT_TRUE(eps[1].ss_isoch_companion().has_value());
  ExpectSsIsochEpCompEq(first_isoch_comp, eps[1].ss_isoch_companion().value());

  // Third endpoint is still reached cleanly.
  ExpectEndpointEq(trailing_ep, eps[2].descriptor());
  EXPECT_FALSE(eps[2].has_companion());
  EXPECT_FALSE(eps[2].ss_isoch_companion().has_value());
}

TEST(InterfaceListUnitTest, ZeroedEndpointDescriptorEqualityComparesPointer) {
  constexpr usb_endpoint_info_descriptor_t kZeroedEp = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = 0,
      .bm_attributes = 0,
      .w_max_packet_size = 0,
      .b_interval = 0,
  };
  const auto intf = MakeInterface(/*number=*/0, /*alt_setting=*/0, /*num_endpoints=*/3);

  std::vector<uint8_t> buf;
  AppendStruct(buf, intf);
  AppendStruct(buf, kZeroedEp);
  AppendStruct(buf, kZeroedEp);
  AppendStruct(buf, kTestHsConfig.ep2);

  UnownedInterfaceList list(buf, /*skip_alt=*/true);
  ASSERT_EQ(std::distance(list.begin(), list.end()), 1);

  const EndpointList ep_list = list.begin()->GetEndpointList();
  auto it0 = ep_list.begin();
  ASSERT_NE(it0, ep_list.end());
  auto it1 = it0;
  ++it1;
  ASSERT_NE(it1, ep_list.end());
  EXPECT_NE(it0, it1);
  EXPECT_NE(it0->descriptor(), it1->descriptor());

  ExpectEndpointEq(kZeroedEp, it0->descriptor());
  ExpectEndpointEq(kZeroedEp, it1->descriptor());

  auto it2 = it1;
  ++it2;
  ASSERT_NE(it2, ep_list.end());
  ExpectEndpointEq(kTestHsConfig.ep2, it2->descriptor());
  EXPECT_EQ(++it2, ep_list.end());
}

TEST_F(InterfaceListTest, BinaryHidKeyboardDescriptorParsing) {
  server_.SetDescriptors(std::vector<uint8_t>(std::begin(kBinaryHidKeyboardDescriptor),
                                              std::end(kBinaryHidKeyboardDescriptor)));
  zx::result list = InterfaceList::Create(client_.borrow(), /*skip_alt=*/true);
  ASSERT_OK(list);

  const usb_hid_descriptor_t* hid_desc = nullptr;
  const usb_endpoint_info_descriptor_t* ep_desc = nullptr;
  size_t iface_count = 0;

  for (const auto& iface : *list) {
    iface_count++;
    EXPECT_EQ(iface.descriptor()->b_interface_number, 1u);
    EXPECT_EQ(iface.descriptor()->b_interface_class,
              fidl::ToUnderlying(fdescriptor::UsbClass::kHid));

    for (const auto& desc : iface.GetDescriptorList()) {
      if (desc.b_descriptor_type == fdescriptor::DescriptorType::kHid) {
        ASSERT_GE(desc.b_length, sizeof(usb_hid_descriptor_t) + sizeof(usb_hid_descriptor_entry_t));
        hid_desc = reinterpret_cast<const usb_hid_descriptor_t*>(&desc);
      } else if (desc.b_descriptor_type == fdescriptor::DescriptorType::kEndpoint) {
        ASSERT_GE(desc.b_length, sizeof(usb_endpoint_info_descriptor_t));
        ep_desc = reinterpret_cast<const usb_endpoint_info_descriptor_t*>(&desc);
      } else {
        FAIL() << "Unexpected descriptor type " << static_cast<unsigned>(desc.b_descriptor_type);
      }
    }
  }

  EXPECT_EQ(iface_count, 1u);
  ASSERT_NE(hid_desc, nullptr);
  EXPECT_EQ(le16toh(hid_desc->bcdHID), 0x0110u);
  EXPECT_EQ(hid_desc->bNumDescriptors, 1u);
  EXPECT_EQ(hid_desc->descriptors[0].bDescriptorType, 0x22u);
  EXPECT_EQ(le16toh(hid_desc->descriptors[0].wDescriptorLength), 106u);

  ASSERT_NE(ep_desc, nullptr);
  EXPECT_EQ(usb_ep_direction(ep_desc), fdescriptor::EndpointDirection::kIn);
  EXPECT_EQ(usb_ep_type(ep_desc), fdescriptor::EndpointType::kInterrupt);
  EXPECT_EQ(usb_ep_num(ep_desc), 2u);
  EXPECT_EQ(usb_ep_max_packet(ep_desc), 8u);
}

TEST(InterfaceListUnitTest, DescriptorListStopsAtInterfaceAndIadBoundaries) {
  const auto intf0 = MakeInterface(/*number=*/0);
  const auto ep0 = MakeEndpoint(0x81, fdescriptor::EndpointType::kBulk);
  const auto iad = MakeIad(/*first_interface=*/1, /*interface_count=*/1);
  const auto intf1 = MakeInterface(/*number=*/1);
  const auto intf2 = MakeInterface(/*number=*/2);
  const auto ep2 = MakeEndpoint(0x82, fdescriptor::EndpointType::kInterrupt, 64, 1);

  // Layout: intf0 | hid | ep0 | IAD | intf1 | hid | intf2 | ep2
  std::vector<uint8_t> buf;
  AppendStruct(buf, intf0);
  AppendStruct(buf, kTestHidDescriptor);
  AppendStruct(buf, ep0);
  AppendStruct(buf, iad);
  AppendStruct(buf, intf1);
  AppendStruct(buf, kTestHidDescriptor);
  AppendStruct(buf, intf2);
  AppendStruct(buf, ep2);

  UnownedInterfaceList list(buf, /*skip_alt=*/true);
  auto it = list.begin();
  ASSERT_NE(it, list.end());

  // intf0's DescriptorList stops at the intervening IAD boundary and stays at end() if incremented.
  const DescriptorList intf0_descs = it->GetDescriptorList();
  std::vector<uint8_t> intf0_types;
  auto intf0_desc_it = intf0_descs.begin();
  for (; intf0_desc_it != intf0_descs.end(); ++intf0_desc_it) {
    intf0_types.push_back(intf0_desc_it->b_descriptor_type);
  }
  EXPECT_EQ(intf0_desc_it, intf0_descs.end());
  EXPECT_EQ(++intf0_desc_it, intf0_descs.end());
  ASSERT_EQ(intf0_types.size(), 2u);
  EXPECT_EQ(intf0_types[0], fidl::ToUnderlying(fdescriptor::DescriptorType::kHid));
  EXPECT_EQ(intf0_types[1], fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint));

  // intf1's DescriptorList stops at the next kInterface boundary and stays at end() if incremented.
  ++it;
  ASSERT_NE(it, list.end());
  const DescriptorList intf1_descs = it->GetDescriptorList();
  std::vector<uint8_t> intf1_types;
  auto intf1_desc_it = intf1_descs.begin();
  for (; intf1_desc_it != intf1_descs.end(); ++intf1_desc_it) {
    intf1_types.push_back(intf1_desc_it->b_descriptor_type);
  }
  EXPECT_EQ(intf1_desc_it, intf1_descs.end());
  EXPECT_EQ(++intf1_desc_it, intf1_descs.end());
  ASSERT_EQ(intf1_types.size(), 1u);
  EXPECT_EQ(intf1_types[0], fidl::ToUnderlying(fdescriptor::DescriptorType::kHid));

  // intf2's DescriptorList reads until buffer end.
  ++it;
  ASSERT_NE(it, list.end());
  std::vector<uint8_t> intf2_types;
  for (const auto& desc : it->GetDescriptorList()) {
    intf2_types.push_back(desc.b_descriptor_type);
  }
  ASSERT_EQ(intf2_types.size(), 1u);
  EXPECT_EQ(intf2_types[0], fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint));

  EXPECT_EQ(++it, list.end());
}

TEST_F(InterfaceListTest, InterfaceAssociationSkipAltAndIncludeAlt) {
  server_.SetDescriptorsFrom(kTestAssocConfig);

  struct ExpectedInterface {
    usb_interface_info_descriptor_t interface;
    size_t length;
    const usb_interface_assoc_descriptor_t* association;
  };

  // skip_alt = true
  {
    const ExpectedInterface expected[] = {
        {
            .interface = kTestAssocConfig.interface1,
            .length = offsetof(AssocConfig, interface2) - offsetof(AssocConfig, interface1),
            .association = &kTestAssocConfig.association,
        },
        {
            .interface = kTestAssocConfig.interface2,
            .length = offsetof(AssocConfig, interface3) - offsetof(AssocConfig, interface2),
            .association = &kTestAssocConfig.association,
        },
        {
            .interface = kTestAssocConfig.interface3,
            .length = sizeof(kTestAssocConfig.interface3),
            .association = nullptr,
        },
    };

    zx::result list = InterfaceList::Create(client_.borrow(), /*skip_alt=*/true);
    ASSERT_OK(list);

    size_t i = 0;
    for (const auto& iface : *list) {
      ASSERT_LT(i, std::size(expected));
      ExpectInterfaceEq(expected[i].interface, iface.descriptor());
      EXPECT_EQ(iface.length(/*skip_alt=*/true), expected[i].length);
      if (expected[i].association) {
        ExpectAssocEq(*expected[i].association, iface.association());
      } else {
        EXPECT_EQ(iface.association(), nullptr);
      }
      i++;
    }
    EXPECT_EQ(i, std::size(expected));
  }

  // skip_alt = false
  {
    const ExpectedInterface expected[] = {
        {
            .interface = kTestAssocConfig.interface1,
            .length = offsetof(AssocConfig, alt_interface1) - offsetof(AssocConfig, interface1),
            .association = &kTestAssocConfig.association,
        },
        {
            .interface = kTestAssocConfig.alt_interface1,
            .length = offsetof(AssocConfig, interface2) - offsetof(AssocConfig, alt_interface1),
            .association = &kTestAssocConfig.association,
        },
        {
            .interface = kTestAssocConfig.interface2,
            .length = offsetof(AssocConfig, alt_interface2) - offsetof(AssocConfig, interface2),
            .association = &kTestAssocConfig.association,
        },
        {
            .interface = kTestAssocConfig.alt_interface2,
            .length = offsetof(AssocConfig, interface3) - offsetof(AssocConfig, alt_interface2),
            .association = &kTestAssocConfig.association,
        },
        {
            .interface = kTestAssocConfig.interface3,
            .length = sizeof(kTestAssocConfig.interface3),
            .association = nullptr,
        },
    };

    zx::result list = InterfaceList::Create(client_.borrow(), /*skip_alt=*/false);
    ASSERT_OK(list);

    size_t i = 0;
    for (const auto& iface : *list) {
      ASSERT_LT(i, std::size(expected));
      ExpectInterfaceEq(expected[i].interface, iface.descriptor());
      EXPECT_EQ(iface.length(/*skip_alt=*/false), expected[i].length);
      if (expected[i].association) {
        ExpectAssocEq(*expected[i].association, iface.association());
      } else {
        EXPECT_EQ(iface.association(), nullptr);
      }
      i++;
    }
    EXPECT_EQ(i, std::size(expected));
  }
}

TEST(InterfaceListUnitTest, InterfaceLengthStopsBeforeNextInterfaceIadAndBufferEnd) {
  struct Layout {
    usb_interface_info_descriptor_t intf0;
    usb_endpoint_info_descriptor_t ep0;
    usb_interface_info_descriptor_t intf0_alt1;
    usb_endpoint_info_descriptor_t ep0_alt1;
    usb_interface_assoc_descriptor_t iad;
    usb_interface_info_descriptor_t intf1;
    usb_endpoint_info_descriptor_t ep1;
  } __attribute__((packed));

  constexpr Layout kLayout = {
      .intf0 = MakeInterface(/*number=*/0, /*alt_setting=*/0, /*num_endpoints=*/1),
      .ep0 = MakeEndpoint(0x81, fdescriptor::EndpointType::kBulk),
      .intf0_alt1 = MakeInterface(/*number=*/0, /*alt_setting=*/1, /*num_endpoints=*/1),
      .ep0_alt1 = MakeEndpoint(0x81, fdescriptor::EndpointType::kIsochronous, 512, 1),
      .iad = MakeIad(/*first_interface=*/1, /*interface_count=*/1),
      .intf1 = MakeInterface(/*number=*/1, /*alt_setting=*/0, /*num_endpoints=*/1),
      .ep1 = MakeEndpoint(0x82, fdescriptor::EndpointType::kBulk),
  };

  const std::vector<uint8_t> buf = ToBytes(kLayout);

  // skip_alt = true: intf0 skips intf0_alt1 and stops strictly before intervening IAD.
  {
    UnownedInterfaceList list(buf, /*skip_alt=*/true);
    auto it = list.begin();
    ASSERT_NE(it, list.end());
    EXPECT_EQ(it->length(/*skip_alt=*/true), offsetof(Layout, iad) - offsetof(Layout, intf0));
    EXPECT_EQ(it->length(/*skip_alt=*/false),
              offsetof(Layout, intf0_alt1) - offsetof(Layout, intf0));

    ++it;
    ASSERT_NE(it, list.end());
    ExpectAssocEq(kLayout.iad, it->association());
    EXPECT_EQ(it->length(/*skip_alt=*/true), sizeof(Layout) - offsetof(Layout, intf1));
    EXPECT_EQ(++it, list.end());
  }

  // skip_alt = false: intf0 stops at intf0_alt1, intf0_alt1 stops at IAD, intf1 stops at end.
  {
    UnownedInterfaceList list(buf, /*skip_alt=*/false);
    auto it = list.begin();
    ASSERT_NE(it, list.end());
    EXPECT_EQ(it->length(/*skip_alt=*/false),
              offsetof(Layout, intf0_alt1) - offsetof(Layout, intf0));

    ++it;
    ASSERT_NE(it, list.end());
    EXPECT_EQ(it->length(/*skip_alt=*/false), offsetof(Layout, iad) - offsetof(Layout, intf0_alt1));

    ++it;
    ASSERT_NE(it, list.end());
    EXPECT_EQ(it->length(/*skip_alt=*/false), sizeof(Layout) - offsetof(Layout, intf1));
    EXPECT_EQ(++it, list.end());
  }
}

TEST(InterfaceListUnitTest, IadZeroInterfaceCountDoesNotUnderflow) {
  // Leading IAD with b_interface_count == 0 (exercises Interface constructor).
  {
    std::vector<uint8_t> buf;
    AppendStruct(buf, MakeIad(/*first_interface=*/0, /*interface_count=*/0));
    AppendStruct(buf, MakeInterface(/*number=*/0));
    AppendStruct(buf, MakeInterface(/*number=*/1));

    for (bool skip_alt : {true, false}) {
      UnownedInterfaceList list(buf, skip_alt);
      size_t count = 0;
      for (const auto& iface : list) {
        EXPECT_EQ(iface.association(), nullptr);
        count++;
      }
      EXPECT_EQ(count, 2u);
    }
  }

  // Intervening IAD with b_interface_count == 0 replacing an active association (exercises Next).
  {
    const auto active_iad = MakeIad(/*first_interface=*/0, /*interface_count=*/2);
    const auto zero_iad = MakeIad(/*first_interface=*/1, /*interface_count=*/0);
    std::vector<uint8_t> buf;
    AppendStruct(buf, active_iad);
    AppendStruct(buf, MakeInterface(/*number=*/0));
    AppendStruct(buf, zero_iad);
    AppendStruct(buf, MakeInterface(/*number=*/1));
    AppendStruct(buf, MakeInterface(/*number=*/2));

    UnownedInterfaceList list(buf, /*skip_alt=*/true);
    auto it = list.begin();
    ASSERT_NE(it, list.end());
    ExpectAssocEq(active_iad, it->association());

    ++it;
    ASSERT_NE(it, list.end());
    EXPECT_EQ(it->association(), nullptr);

    ++it;
    ASSERT_NE(it, list.end());
    EXPECT_EQ(it->association(), nullptr);

    EXPECT_EQ(++it, list.end());
  }
}

TEST(InterfaceListUnitTest, MultipleConsecutiveIadsBindStrictlyToFirst) {
  const auto iad1 = MakeIad(/*first_interface=*/0, /*interface_count=*/1, /*function_class=*/1);
  const auto iad2 = MakeIad(/*first_interface=*/2, /*interface_count=*/2, /*function_class=*/2);

  std::vector<uint8_t> buf;
  AppendStruct(buf, iad1);
  AppendStruct(buf, iad2);
  AppendStruct(buf, MakeInterface(/*number=*/0));
  AppendStruct(buf, MakeInterface(/*number=*/1));

  UnownedInterfaceList list(buf, /*skip_alt=*/true);
  auto it = list.begin();
  ASSERT_NE(it, list.end());
  ExpectAssocEq(iad1, it->association());

  // iad1 had interface_count == 1, so interface 1 must not be associated (iad2 was ignored).
  ++it;
  ASSERT_NE(it, list.end());
  EXPECT_EQ(it->association(), nullptr);
  EXPECT_EQ(++it, list.end());
}

TEST(InterfaceListUnitTest, IadWithNonZeroAltFirstInterfaceWhenIncludeAlt) {
  const auto iad = MakeIad(/*first_interface=*/0, /*interface_count=*/1);

  // Case 1: At the start of the buffer (exercises Interface constructor).
  {
    std::vector<uint8_t> buf;
    AppendStruct(buf, iad);
    AppendStruct(buf, MakeInterface(/*number=*/0, /*alt_setting=*/1));
    AppendStruct(buf, MakeInterface(/*number=*/0, /*alt_setting=*/0));
    AppendStruct(buf, MakeInterface(/*number=*/1, /*alt_setting=*/0));

    UnownedInterfaceList list(buf, /*skip_alt=*/false);
    auto it = list.begin();
    ASSERT_NE(it, list.end());
    EXPECT_EQ(it->descriptor()->b_alternate_setting, 1u);
    ExpectAssocEq(iad, it->association());

    ++it;
    ASSERT_NE(it, list.end());
    EXPECT_EQ(it->descriptor()->b_alternate_setting, 0u);
    ExpectAssocEq(iad, it->association());

    ++it;
    ASSERT_NE(it, list.end());
    EXPECT_EQ(it->descriptor()->b_interface_number, 1u);
    EXPECT_EQ(it->association(), nullptr);

    EXPECT_EQ(++it, list.end());
  }

  // Case 2: Following an unassociated interface (exercises Interface::Next).
  {
    std::vector<uint8_t> buf;
    AppendStruct(buf, MakeInterface(/*number=*/0, /*alt_setting=*/0));
    AppendStruct(buf, iad);
    AppendStruct(buf, MakeInterface(/*number=*/1, /*alt_setting=*/1));
    AppendStruct(buf, MakeInterface(/*number=*/1, /*alt_setting=*/0));
    AppendStruct(buf, MakeInterface(/*number=*/2, /*alt_setting=*/0));

    UnownedInterfaceList list(buf, /*skip_alt=*/false);
    auto it = list.begin();
    ASSERT_NE(it, list.end());
    EXPECT_EQ(it->association(), nullptr);

    ++it;
    ASSERT_NE(it, list.end());
    EXPECT_EQ(it->descriptor()->b_alternate_setting, 1u);
    ExpectAssocEq(iad, it->association());

    ++it;
    ASSERT_NE(it, list.end());
    EXPECT_EQ(it->descriptor()->b_alternate_setting, 0u);
    ExpectAssocEq(iad, it->association());

    ++it;
    ASSERT_NE(it, list.end());
    EXPECT_EQ(it->descriptor()->b_interface_number, 2u);
    EXPECT_EQ(it->association(), nullptr);

    EXPECT_EQ(++it, list.end());
  }
}

TEST(DescriptorIterTest, DefaultAndBasicNavigation) {
  DescriptorIter empty_iter;
  EXPECT_TRUE(empty_iter.descriptors().empty());
  EXPECT_TRUE(empty_iter.remaining().empty());
  EXPECT_EQ(empty_iter.Peek(), nullptr);
  EXPECT_FALSE(empty_iter.Advance());
  EXPECT_EQ(empty_iter.GetStructure(1), nullptr);
  EXPECT_EQ(empty_iter.GetStruct<usb_interface_info_descriptor_t>(), nullptr);
  EXPECT_EQ(empty_iter.NextInterface(/*skip_alt=*/false), nullptr);
  EXPECT_EQ(empty_iter.NextEndpoint(), nullptr);
  EXPECT_EQ(empty_iter.NextSsEpComp(), nullptr);
  EXPECT_EQ(empty_iter.NextSsIsochEpComp(), nullptr);

  const auto intf = MakeInterface(/*number=*/0);
  const auto ep = MakeEndpoint(0x81, fdescriptor::EndpointType::kBulk);
  std::vector<uint8_t> buf;
  AppendStruct(buf, intf);
  AppendStruct(buf, ep);

  DescriptorIter iter(buf);
  EXPECT_EQ(iter.descriptors().size(), buf.size());
  EXPECT_EQ(iter.remaining().size(), buf.size());
  EXPECT_EQ(iter.end_ptr(), buf.data() + buf.size());

  const usb_descriptor_header_t* hdr = iter.Peek();
  ASSERT_NE(hdr, nullptr);
  EXPECT_EQ(hdr->b_length, sizeof(intf));
  EXPECT_EQ(hdr->b_descriptor_type, fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface));

  EXPECT_TRUE(iter.Advance());
  EXPECT_EQ(iter.remaining().size(), sizeof(ep));

  hdr = iter.Peek();
  ASSERT_NE(hdr, nullptr);
  EXPECT_EQ(hdr->b_length, sizeof(ep));
  EXPECT_EQ(hdr->b_descriptor_type, fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint));

  EXPECT_TRUE(iter.Advance());
  EXPECT_TRUE(iter.remaining().empty());
  EXPECT_EQ(iter.Peek(), nullptr);
  EXPECT_FALSE(iter.Advance());

  iter.Reset();
  EXPECT_EQ(iter.remaining().size(), buf.size());
  hdr = iter.Peek();
  ASSERT_NE(hdr, nullptr);
  EXPECT_EQ(hdr->b_descriptor_type, fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface));
}

TEST(DescriptorIterTest, GetStructureAndGetStruct) {
  const auto intf = MakeInterface(/*number=*/2);
  std::vector<uint8_t> buf = ToBytes(intf);

  DescriptorIter iter(buf);
  EXPECT_EQ(iter.GetStructure(0), nullptr);
  EXPECT_EQ(iter.GetStructure(buf.size() + 1), nullptr);
  EXPECT_EQ(iter.GetStructure(std::numeric_limits<size_t>::max()), nullptr);
  EXPECT_EQ(iter.GetStructure(sizeof(intf)), buf.data());

  const auto* typed = iter.GetStruct<usb_interface_info_descriptor_t>();
  ExpectInterfaceEq(intf, typed);

  ASSERT_TRUE(iter.Advance());
  // After advancing past the end, non-zero offset + huge size must not overflow.
  EXPECT_EQ(iter.GetStructure(1), nullptr);
  EXPECT_EQ(iter.GetStructure(std::numeric_limits<size_t>::max()), nullptr);
  EXPECT_EQ(iter.GetStruct<usb_interface_info_descriptor_t>(), nullptr);

  // b_length < sizeof(T): Peek succeeds (>= 2 and <= remaining), and GetStructure/GetStruct<T>
  // reject requests larger than b_length even when enough trailing bytes remain in the buffer.
  std::vector<uint8_t> short_len_buf = ToBytes(intf);
  short_len_buf.insert(short_len_buf.end(), 8, 0);
  short_len_buf[0] = 5;
  DescriptorIter short_iter(short_len_buf);
  ASSERT_NE(short_iter.Peek(), nullptr);
  EXPECT_EQ(short_iter.GetStructure(sizeof(usb_descriptor_header_t)), short_len_buf.data());
  EXPECT_EQ(short_iter.GetStructure(5), short_len_buf.data());
  EXPECT_EQ(short_iter.GetStructure(sizeof(intf)), nullptr);
  EXPECT_NE(short_iter.GetStruct<usb_descriptor_header_t>(), nullptr);
  EXPECT_EQ(short_iter.GetStruct<usb_interface_info_descriptor_t>(), nullptr);

  // b_length > remaining: Peek, GetStructure, and GetStruct<T> all return nullptr.
  std::vector<uint8_t> overflow_len_buf = ToBytes(intf);
  overflow_len_buf[0] = sizeof(intf) + 1;
  DescriptorIter overflow_iter(overflow_len_buf);
  EXPECT_EQ(overflow_iter.Peek(), nullptr);
  EXPECT_EQ(overflow_iter.GetStructure(sizeof(usb_descriptor_header_t)), nullptr);
  EXPECT_EQ(overflow_iter.GetStructure(sizeof(intf)), nullptr);
  EXPECT_EQ(overflow_iter.GetStruct<usb_interface_info_descriptor_t>(), nullptr);
}

TEST(DescriptorIterTest, NextInterfaceWithAndWithoutAssoc) {
  const auto intf0 = MakeInterface(/*number=*/0, /*alt_setting=*/0);
  const auto intf0_alt1 = MakeInterface(/*number=*/0, /*alt_setting=*/1);
  const auto iad1 = MakeIad(/*first_interface=*/1, /*interface_count=*/1, /*function_class=*/1);
  const auto iad2 = MakeIad(/*first_interface=*/2, /*interface_count=*/1, /*function_class=*/2);
  const auto intf1 = MakeInterface(/*number=*/1, /*alt_setting=*/0);
  const auto trailing_iad = MakeIad(/*first_interface=*/3, /*interface_count=*/1);

  std::vector<uint8_t> buf;
  AppendStruct(buf, intf0);
  AppendStruct(buf, intf0_alt1);
  AppendStruct(buf, iad1);
  AppendStruct(buf, iad2);
  AppendStruct(buf, intf1);
  AppendStruct(buf, trailing_iad);

  // Without assoc parameter.
  {
    DescriptorIter iter(buf);
    ExpectInterfaceEq(intf0, iter.NextInterface(/*skip_alt=*/true));
    ExpectInterfaceEq(intf1, iter.NextInterface(/*skip_alt=*/true));
    EXPECT_EQ(iter.NextInterface(/*skip_alt=*/true), nullptr);
  }

  // With assoc parameter: unchanged when no IAD precedes interface or when no interface is found.
  {
    const auto sentinel_iad = MakeIad(/*first_interface=*/99, /*interface_count=*/1);
    const usb_interface_assoc_descriptor_t* assoc = &sentinel_iad;
    DescriptorIter iter(buf);

    ExpectInterfaceEq(intf0, iter.NextInterface(/*skip_alt=*/false, &assoc));
    EXPECT_EQ(assoc, &sentinel_iad);

    ExpectInterfaceEq(intf0_alt1, iter.NextInterface(/*skip_alt=*/false, &assoc));
    EXPECT_EQ(assoc, &sentinel_iad);

    // Consecutive IADs bind strictly to the first (iad1).
    ExpectInterfaceEq(intf1, iter.NextInterface(/*skip_alt=*/false, &assoc));
    ExpectAssocEq(iad1, assoc);

    // Trailing IAD without a following interface leaves *assoc unchanged.
    assoc = &sentinel_iad;
    EXPECT_EQ(iter.NextInterface(/*skip_alt=*/false, &assoc), nullptr);
    EXPECT_EQ(assoc, &sentinel_iad);
  }
}

TEST(DescriptorIterTest, NextEndpointAndSuperSpeedCompanionsAndBoundaries) {
  // NextEndpoint skips non-endpoint descriptors and stops without advancing at kInterface and IAD.
  {
    const auto intf0 = MakeInterface(/*number=*/0);
    const auto ep0 = MakeEndpoint(0x81, fdescriptor::EndpointType::kBulk);
    const auto intf1 = MakeInterface(/*number=*/1);
    const auto ep1 = MakeEndpoint(0x02, fdescriptor::EndpointType::kBulk);
    const auto iad = MakeIad(/*first_interface=*/2, /*interface_count=*/1);
    const auto intf2 = MakeInterface(/*number=*/2);

    std::vector<uint8_t> buf;
    AppendStruct(buf, intf0);
    AppendStruct(buf, kTestHidDescriptor);
    AppendStruct(buf, ep0);
    AppendStruct(buf, intf1);
    AppendStruct(buf, ep1);
    AppendStruct(buf, iad);
    AppendStruct(buf, intf2);

    DescriptorIter iter(buf);
    ASSERT_NE(iter.NextInterface(/*skip_alt=*/false), nullptr);
    ExpectEndpointEq(ep0, iter.NextEndpoint());
    EXPECT_EQ(iter.NextEndpoint(), nullptr);
    ASSERT_NE(iter.Peek(), nullptr);
    EXPECT_EQ(iter.Peek()->b_descriptor_type,
              fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface));

    ASSERT_NE(iter.NextInterface(/*skip_alt=*/false), nullptr);
    ExpectEndpointEq(ep1, iter.NextEndpoint());
    EXPECT_EQ(iter.NextEndpoint(), nullptr);
    ASSERT_NE(iter.Peek(), nullptr);
    EXPECT_EQ(iter.Peek()->b_descriptor_type,
              fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation));

    const usb_interface_assoc_descriptor_t* assoc = nullptr;
    ExpectInterfaceEq(intf2, iter.NextInterface(/*skip_alt=*/false, &assoc));
    ExpectAssocEq(iad, assoc);
    EXPECT_EQ(iter.NextEndpoint(), nullptr);
  }

  // NextSsEpComp and NextSsIsochEpComp in standard order, stopping at kEndpoint.
  {
    const auto ep2 = MakeEndpoint(0x02, fdescriptor::EndpointType::kBulk);
    std::vector<uint8_t> buf = ToBytes(kTestSsIsochConfig);
    AppendStruct(buf, ep2);

    DescriptorIter iter(buf);
    ASSERT_NE(iter.NextInterface(/*skip_alt=*/false), nullptr);
    ASSERT_NE(iter.NextEndpoint(), nullptr);
    ExpectSsEpCompEq(kTestSsIsochConfig.ss_comp, iter.NextSsEpComp());
    ExpectSsIsochEpCompEq(kTestSsIsochConfig.ss_isoch_comp, iter.NextSsIsochEpComp());
    EXPECT_EQ(iter.NextSsEpComp(), nullptr);
    EXPECT_EQ(iter.NextSsIsochEpComp(), nullptr);
    ASSERT_NE(iter.Peek(), nullptr);
    EXPECT_EQ(iter.Peek()->b_descriptor_type,
              fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint));

    // Calling NextSsIsochEpComp directly skips over ss_comp.
    iter.Reset();
    ASSERT_NE(iter.NextInterface(/*skip_alt=*/false), nullptr);
    ASSERT_NE(iter.NextEndpoint(), nullptr);
    ExpectSsIsochEpCompEq(kTestSsIsochConfig.ss_isoch_comp, iter.NextSsIsochEpComp());
    EXPECT_EQ(iter.NextSsIsochEpComp(), nullptr);
    ASSERT_NE(iter.Peek(), nullptr);
    EXPECT_EQ(iter.Peek()->b_descriptor_type,
              fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint));
  }

  // Reversed order, stopping at kInterface.
  {
    const auto intf1 = MakeInterface(/*number=*/1);
    std::vector<uint8_t> buf = ToBytes(kTestReversedSsIsochConfig);
    AppendStruct(buf, intf1);

    DescriptorIter iter(buf);
    ASSERT_NE(iter.NextInterface(/*skip_alt=*/false), nullptr);
    ASSERT_NE(iter.NextEndpoint(), nullptr);
    ExpectSsIsochEpCompEq(kTestReversedSsIsochConfig.ss_isoch_comp, iter.NextSsIsochEpComp());
    ExpectSsEpCompEq(kTestReversedSsIsochConfig.ss_comp, iter.NextSsEpComp());
    EXPECT_EQ(iter.NextSsEpComp(), nullptr);
    EXPECT_EQ(iter.NextSsIsochEpComp(), nullptr);
    ASSERT_NE(iter.Peek(), nullptr);
    EXPECT_EQ(iter.Peek()->b_descriptor_type,
              fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface));

    // Calling NextSsEpComp directly skips over ss_isoch_comp.
    iter.Reset();
    ASSERT_NE(iter.NextInterface(/*skip_alt=*/false), nullptr);
    ASSERT_NE(iter.NextEndpoint(), nullptr);
    ExpectSsEpCompEq(kTestReversedSsIsochConfig.ss_comp, iter.NextSsEpComp());
    EXPECT_EQ(iter.NextSsEpComp(), nullptr);
    ASSERT_NE(iter.Peek(), nullptr);
    EXPECT_EQ(iter.Peek()->b_descriptor_type,
              fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface));
  }

  // NextSsEpComp and NextSsIsochEpComp stop at kInterfaceAssociation without advancing.
  {
    std::vector<uint8_t> buf;
    AppendStruct(buf, MakeInterface(/*number=*/0));
    AppendStruct(buf, MakeEndpoint(0x81, fdescriptor::EndpointType::kIsochronous, 1024, 1));
    AppendStruct(buf, MakeIad(/*first_interface=*/1, /*interface_count=*/1));
    AppendStruct(buf, MakeInterface(/*number=*/1));

    DescriptorIter iter(buf);
    ASSERT_NE(iter.NextInterface(/*skip_alt=*/false), nullptr);
    ASSERT_NE(iter.NextEndpoint(), nullptr);
    EXPECT_EQ(iter.NextSsEpComp(), nullptr);
    EXPECT_EQ(iter.NextSsIsochEpComp(), nullptr);
    ASSERT_NE(iter.Peek(), nullptr);
    EXPECT_EQ(iter.Peek()->b_descriptor_type,
              fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation));
  }
}

TEST_F(InterfaceListTest, EmptyDescriptorBuffer) {
  server_.SetDescriptors({});
  zx::result list = InterfaceList::Create(client_.borrow(), /*skip_alt=*/true);
  ASSERT_OK(list);
  EXPECT_TRUE(list->descriptors().empty());
  EXPECT_EQ(list->descriptors().size(), 0u);
  EXPECT_EQ(list->begin(), list->end());
  EXPECT_EQ(list->cbegin(), list->cend());
  EXPECT_EQ(std::distance(list->begin(), list->end()), 0);
  EXPECT_EQ(std::ranges::distance(*list), 0);

  UnownedInterfaceList unowned(std::span<const uint8_t>{}, /*skip_alt=*/false);
  EXPECT_TRUE(unowned.descriptors().empty());
  EXPECT_EQ(unowned.begin(), unowned.end());

  // A non-empty descriptor buffer with zero interfaces still yields an empty interface range.
  InterfaceList zero_iface_list(ToBytes(kTestHidDescriptor), /*skip_alt=*/true);
  EXPECT_FALSE(zero_iface_list.descriptors().empty());
  EXPECT_EQ(zero_iface_list.begin(), zero_iface_list.end());
  EXPECT_EQ(std::ranges::distance(zero_iface_list), 0);

  // Default-constructed iterators equal end() and remain safely at end() when incremented.
  UnownedInterfaceList::iterator default_iface_it;
  EXPECT_EQ(default_iface_it, default_iface_it);
  EXPECT_EQ(default_iface_it, unowned.end());
  EXPECT_EQ(++default_iface_it, unowned.end());

  EndpointList empty_eps(DescriptorIter{}, nullptr);
  EndpointList::iterator default_ep_it;
  EXPECT_EQ(default_ep_it, default_ep_it);
  EXPECT_EQ(default_ep_it, empty_eps.end());
  EXPECT_EQ(++default_ep_it, empty_eps.end());

  DescriptorList empty_descs(DescriptorIter{}, nullptr);
  DescriptorList::iterator default_desc_it;
  EXPECT_EQ(default_desc_it, default_desc_it);
  EXPECT_EQ(default_desc_it, empty_descs.end());
  EXPECT_EQ(++default_desc_it, empty_descs.end());
}

TEST(InterfaceListUnitTest, MalformedHeadersAndTruncatedDescriptors) {
  // 1-byte truncated header.
  {
    const uint8_t one_byte[] = {1};
    DescriptorIter iter(one_byte);
    EXPECT_EQ(iter.Peek(), nullptr);
    EXPECT_FALSE(iter.Advance());
    UnownedInterfaceList list(one_byte, /*skip_alt=*/false);
    EXPECT_EQ(list.begin(), list.end());
  }

  // b_length == 0 (must not infinite-loop).
  {
    std::vector<uint8_t> buf = ToBytes(MakeInterface(/*number=*/0));
    buf[0] = 0;
    DescriptorIter iter(buf);
    EXPECT_EQ(iter.Peek(), nullptr);
    EXPECT_FALSE(iter.Advance());
    UnownedInterfaceList list(buf, /*skip_alt=*/false);
    EXPECT_EQ(list.begin(), list.end());
  }

  // b_length == 1 (smaller than usb_descriptor_header_t).
  {
    std::vector<uint8_t> buf = ToBytes(MakeInterface(/*number=*/0));
    buf[0] = 1;
    DescriptorIter iter(buf);
    EXPECT_EQ(iter.Peek(), nullptr);
    EXPECT_FALSE(iter.Advance());
    UnownedInterfaceList list(buf, /*skip_alt=*/false);
    EXPECT_EQ(list.begin(), list.end());
  }

  // b_length > remaining.
  {
    std::vector<uint8_t> buf = ToBytes(MakeInterface(/*number=*/0));
    buf[0] = static_cast<uint8_t>(buf.size() + 5);
    DescriptorIter iter(buf);
    EXPECT_EQ(iter.Peek(), nullptr);
    EXPECT_FALSE(iter.Advance());
    UnownedInterfaceList list(buf, /*skip_alt=*/false);
    EXPECT_EQ(list.begin(), list.end());
  }

  // Truncated IAD (b_length = 4 instead of 8).
  {
    std::vector<uint8_t> buf = {
        4,
        fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
        0,
        1,
    };
    AppendStruct(buf, MakeInterface(/*number=*/0));
    DescriptorIter iter(buf);
    const usb_interface_assoc_descriptor_t* assoc = nullptr;
    EXPECT_EQ(iter.NextInterface(/*skip_alt=*/false, &assoc), nullptr);
    EXPECT_EQ(assoc, nullptr);
    UnownedInterfaceList list(buf, /*skip_alt=*/false);
    EXPECT_EQ(list.begin(), list.end());
  }

  // Truncated interface descriptor (b_length = 5 instead of 9).
  {
    const uint8_t trunc_intf[] = {
        5, fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface), 0, 0, 0,
    };
    DescriptorIter iter(trunc_intf);
    EXPECT_EQ(iter.NextInterface(/*skip_alt=*/false), nullptr);
    UnownedInterfaceList list(trunc_intf, /*skip_alt=*/false);
    EXPECT_EQ(list.begin(), list.end());
  }

  // Truncated endpoint descriptor (b_length = 4 instead of 7).
  {
    std::vector<uint8_t> buf;
    AppendStruct(buf, MakeInterface(/*number=*/0, /*alt_setting=*/0, /*num_endpoints=*/1));
    const uint8_t trunc_ep[] = {
        4,
        fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        0x81,
        fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
    };
    buf.insert(buf.end(), std::begin(trunc_ep), std::end(trunc_ep));

    UnownedInterfaceList list(buf, /*skip_alt=*/true);
    ASSERT_EQ(std::distance(list.begin(), list.end()), 1);
    const EndpointList eps = list.begin()->GetEndpointList();
    EXPECT_EQ(eps.begin(), eps.end());

    DescriptorIter iter(buf);
    ASSERT_NE(iter.NextInterface(/*skip_alt=*/true), nullptr);
    EXPECT_EQ(iter.NextEndpoint(), nullptr);
  }
}

TEST(InterfaceListUnitTest, TruncatedSuperSpeedCompanionDescriptors) {
  const auto intf = MakeInterface(/*number=*/0, /*alt_setting=*/0, /*num_endpoints=*/1);
  const auto isoch_ep = MakeEndpoint(0x81, fdescriptor::EndpointType::kIsochronous, 1024, 1);

  // Truncated SS companion: b_length in {0, 1, 2, 4}.
  for (uint8_t len : {uint8_t{0}, uint8_t{1}, uint8_t{2}, uint8_t{4}}) {
    std::vector<uint8_t> buf;
    AppendStruct(buf, intf);
    AppendStruct(buf, isoch_ep);
    usb_ss_ep_comp_descriptor_info_t trunc_comp = MakeSsEpComp();
    trunc_comp.b_length = len;
    AppendStruct(buf, trunc_comp);

    UnownedInterfaceList list(buf, /*skip_alt=*/true);
    ASSERT_EQ(std::distance(list.begin(), list.end()), 1);
    size_t ep_count = 0;
    for (const auto& ep : list.begin()->GetEndpointList()) {
      ep_count++;
      ExpectEndpointEq(isoch_ep, ep.descriptor());
      EXPECT_FALSE(ep.has_companion());
      EXPECT_FALSE(ep.ss_companion().has_value());
      EXPECT_FALSE(ep.ss_isoch_companion().has_value());
    }
    EXPECT_EQ(ep_count, 1u);
  }

  // Truncated SS isoch companion: b_length in {0, 1, 2, 6}, both standalone and after valid
  // ss_comp.
  for (uint8_t len : {uint8_t{0}, uint8_t{1}, uint8_t{2}, uint8_t{6}}) {
    // Standalone after isoch endpoint.
    {
      std::vector<uint8_t> buf;
      AppendStruct(buf, intf);
      AppendStruct(buf, isoch_ep);
      usb_ss_isoch_ep_comp_descriptor_t trunc_isoch = MakeSsIsochEpComp();
      trunc_isoch.b_length = len;
      AppendStruct(buf, trunc_isoch);

      UnownedInterfaceList list(buf, /*skip_alt=*/true);
      ASSERT_EQ(std::distance(list.begin(), list.end()), 1);
      size_t ep_count = 0;
      for (const auto& ep : list.begin()->GetEndpointList()) {
        ep_count++;
        ExpectEndpointEq(isoch_ep, ep.descriptor());
        EXPECT_FALSE(ep.has_companion());
        EXPECT_FALSE(ep.ss_companion().has_value());
        EXPECT_FALSE(ep.ss_isoch_companion().has_value());
      }
      EXPECT_EQ(ep_count, 1u);
    }

    // Following a valid SS companion descriptor.
    {
      const auto valid_ss_comp = MakeSsEpComp(/*max_burst=*/2);
      std::vector<uint8_t> buf;
      AppendStruct(buf, intf);
      AppendStruct(buf, isoch_ep);
      AppendStruct(buf, valid_ss_comp);
      usb_ss_isoch_ep_comp_descriptor_t trunc_isoch = MakeSsIsochEpComp();
      trunc_isoch.b_length = len;
      AppendStruct(buf, trunc_isoch);

      UnownedInterfaceList list(buf, /*skip_alt=*/true);
      ASSERT_EQ(std::distance(list.begin(), list.end()), 1);
      size_t ep_count = 0;
      for (const auto& ep : list.begin()->GetEndpointList()) {
        ep_count++;
        ExpectEndpointEq(isoch_ep, ep.descriptor());
        EXPECT_TRUE(ep.has_companion());
        ASSERT_TRUE(ep.ss_companion().has_value());
        ExpectSsEpCompEq(valid_ss_comp, ep.ss_companion().value());
        EXPECT_FALSE(ep.ss_isoch_companion().has_value());
      }
      EXPECT_EQ(ep_count, 1u);
    }
  }
}

TEST_F(InterfaceListTest, CreateRejectsInvalidClientHandle) {
  fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> invalid_client(ZX_HANDLE_INVALID);

  zx::result result = InterfaceList::Create(invalid_client, /*skip_alt=*/true);
  EXPECT_STATUS(result, ZX_ERR_BAD_HANDLE);
  EXPECT_EQ(server_.get_descriptors_calls(), 0u);
}

TEST_F(InterfaceListTest, CreatePropagatesDomainErrors) {
  const zx_status_t domain_errors[] = {
      ZX_ERR_OUT_OF_RANGE,
      ZX_ERR_BAD_STATE,
      ZX_ERR_INTERNAL,
      ZX_ERR_NOT_SUPPORTED,
  };

  for (zx_status_t err : domain_errors) {
    server_.SetError(err);

    zx::result res = InterfaceList::Create(client_.borrow(), /*skip_alt=*/true);
    EXPECT_STATUS(res, err);
  }

  // A malformed server replying with domain error ZX_OK must map to ZX_ERR_INTERNAL without
  // aborting.
  server_.SetError(ZX_OK);
  zx::result malformed_res = InterfaceList::Create(client_.borrow(), /*skip_alt=*/true);
  EXPECT_STATUS(malformed_res, ZX_ERR_INTERNAL);
}

TEST_F(InterfaceListTest, CreateClosedServerChannelReturnsPeerClosed) {
  zx::result endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb::Usb>();
  ASSERT_OK(endpoints);
  endpoints->server.reset();

  zx::result res = InterfaceList::Create(endpoints->client.borrow(), /*skip_alt=*/true);
  EXPECT_STATUS(res, ZX_ERR_PEER_CLOSED);
}

TEST(InterfaceListOwnershipTest, MoveSemanticsAndDirectConstructors) {
  static_assert(!std::is_default_constructible_v<InterfaceList>);
  static_assert(!std::is_copy_constructible_v<InterfaceList>);
  static_assert(!std::is_copy_assignable_v<InterfaceList>);
  static_assert(std::is_move_constructible_v<InterfaceList>);
  static_assert(std::is_move_assignable_v<InterfaceList>);
  static_assert(!std::is_default_constructible_v<UnownedInterfaceList>);

  // Direct InterfaceList(std::vector<uint8_t>, bool) constructor.
  InterfaceList original(ToBytes(kTestHsConfig), /*skip_alt=*/true);
  ASSERT_FALSE(original.descriptors().empty());
  EXPECT_EQ(original.descriptors().size(), sizeof(kTestHsConfig));
  const uint8_t* const buffer_ptr = original.descriptors().data();
  const usb_interface_info_descriptor_t* const intf_ptr = original.begin()->descriptor();

  // Move construction transfers buffer ownership with pointer stability.
  InterfaceList move_constructed(std::move(original));
  EXPECT_EQ(move_constructed.descriptors().data(), buffer_ptr);
  EXPECT_EQ(move_constructed.descriptors().size(), sizeof(kTestHsConfig));
  EXPECT_EQ(move_constructed.begin()->descriptor(), intf_ptr);
  EXPECT_EQ(std::distance(move_constructed.begin(), move_constructed.end()), 1);

  // Moved-from InterfaceList has an empty descriptor buffer.
  EXPECT_TRUE(original.descriptors().empty());   // NOLINT(bugprone-use-after-move)
  EXPECT_EQ(original.descriptors().size(), 0u);  // NOLINT(bugprone-use-after-move)
  EXPECT_EQ(original.begin(), original.end());   // NOLINT(bugprone-use-after-move)

  // Move assignment transfers both buffer ownership and skip_alt setting.
  InterfaceList move_assigned(ToBytes(kTestSsConfig), /*skip_alt=*/false);
  ASSERT_EQ(std::distance(move_assigned.begin(), move_assigned.end()), 2);
  move_assigned = std::move(move_constructed);

  EXPECT_EQ(move_assigned.descriptors().data(), buffer_ptr);
  EXPECT_EQ(move_assigned.descriptors().size(), sizeof(kTestHsConfig));
  EXPECT_EQ(move_assigned.begin()->descriptor(), intf_ptr);
  EXPECT_EQ(std::distance(move_assigned.begin(), move_assigned.end()), 1);

  // Moved-from source of move assignment has an empty descriptor buffer.
  EXPECT_TRUE(move_constructed.descriptors().empty());          // NOLINT(bugprone-use-after-move)
  EXPECT_EQ(move_constructed.descriptors().size(), 0u);         // NOLINT(bugprone-use-after-move)
  EXPECT_EQ(move_constructed.begin(), move_constructed.end());  // NOLINT(bugprone-use-after-move)

  // Direct UnownedInterfaceList constructors (from span and from DescriptorIter).
  const std::vector<uint8_t> raw = ToBytes(kTestHsConfig);
  UnownedInterfaceList from_span(std::span<const uint8_t>(raw), /*skip_alt=*/false);
  EXPECT_EQ(from_span.descriptors().data(), raw.data());
  EXPECT_EQ(std::distance(from_span.begin(), from_span.end()), 2);

  DescriptorIter iter(raw);
  UnownedInterfaceList from_iter(iter, /*skip_alt=*/true);
  EXPECT_EQ(from_iter.descriptors().data(), raw.data());
  EXPECT_EQ(std::distance(from_iter.begin(), from_iter.end()), 1);
}

}  // namespace
}  // namespace usb_descriptors
