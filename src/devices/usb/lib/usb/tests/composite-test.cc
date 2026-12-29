// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.usb.composite/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async/cpp/task.h>
#include <lib/sync/completion.h>

#include <cstdint>
#include <optional>
#include <vector>

#include <gtest/gtest.h>
#include <usb/composite.h>
#include <usb/descriptors.h>

#include "src/lib/testing/predicates/status.h"

namespace {

namespace fcomposite = fuchsia_hardware_usb_composite;
namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fusb = fuchsia_hardware_usb;

class FakeUsbServer : public fidl::Server<fusb::Usb> {
 public:
  void GetDescriptors(GetDescriptorsCompleter::Sync& completer) override {
    if (descriptors_status_ != ZX_OK) {
      completer.Reply(fit::as_error(descriptors_status_));
      return;
    }
    completer.Reply(fit::ok(fusb::UsbGetDescriptorsResponse{{.descriptors = owned_descriptors_}}));
  }

  void GetConfiguration(GetConfigurationCompleter::Sync& completer) override {
    completer.Reply({{.configuration = configuration_}});
  }

  void GetConfigurationDescriptor(GetConfigurationDescriptorRequest& request,
                                  GetConfigurationDescriptorCompleter::Sync& completer) override {
    last_requested_config_ = request.config();
    if (config_status_ != ZX_OK) {
      completer.Reply(fit::as_error(config_status_));
      return;
    }
    if (request.config() != configuration_) {
      completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
      return;
    }
    completer.Reply(
        fit::ok(fusb::UsbGetConfigurationDescriptorResponse{{.descriptor = config_descriptors_}}));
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
  void GetStringDescriptor(GetStringDescriptorRequest& request,
                           GetStringDescriptorCompleter::Sync& completer) override {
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
  void handle_unknown_method(fidl::UnknownMethodMetadata<fusb::Usb> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

  void set_owned_descriptors(std::vector<uint8_t> descriptors) {
    owned_descriptors_ = std::move(descriptors);
  }
  void set_config_descriptors(std::vector<uint8_t> descriptors) {
    config_descriptors_ = std::move(descriptors);
  }
  void set_configuration(uint8_t configuration) { configuration_ = configuration; }
  void set_descriptors_status(zx_status_t status) { descriptors_status_ = status; }
  void set_config_status(zx_status_t status) { config_status_ = status; }
  std::optional<uint8_t> last_requested_config() const { return last_requested_config_; }

 private:
  std::vector<uint8_t> owned_descriptors_;
  std::vector<uint8_t> config_descriptors_;
  uint8_t configuration_ = 1;
  zx_status_t descriptors_status_ = ZX_OK;
  zx_status_t config_status_ = ZX_OK;
  std::optional<uint8_t> last_requested_config_;
};

class FakeUsbCompositeServer : public fidl::Server<fcomposite::Composite> {
 public:
  void ClaimInterface(ClaimInterfaceRequest& request,
                      ClaimInterfaceCompleter::Sync& completer) override {
    claimed_.push_back(request.interface_number());
    if (close_on_claim_interface_.has_value() &&
        request.interface_number() == *close_on_claim_interface_) {
      completer.Close(ZX_ERR_PEER_CLOSED);
      return;
    }
    if (claim_status_ != ZX_OK) {
      completer.Reply(fit::as_error(claim_status_));
      return;
    }
    completer.Reply(fit::ok());
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fcomposite::Composite> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

  void set_claim_status(zx_status_t status) { claim_status_ = status; }
  void set_close_on_claim_interface(std::optional<uint8_t> interface_number) {
    close_on_claim_interface_ = interface_number;
  }
  const std::vector<uint8_t>& claimed() const { return claimed_; }

 private:
  zx_status_t claim_status_ = ZX_OK;
  std::optional<uint8_t> close_on_claim_interface_;
  std::vector<uint8_t> claimed_;
};

class UsbCompositeHelperTest : public ::testing::Test {
 public:
  void SetUp() override {
    ASSERT_OK(loop_.StartThread("fake-usb-composite"));
    loop_started_ = true;
    auto usb_endpoints = fidl::CreateEndpoints<fusb::Usb>();
    ASSERT_OK(usb_endpoints);
    auto composite_endpoints = fidl::CreateEndpoints<fcomposite::Composite>();
    ASSERT_OK(composite_endpoints);
    RunOnLoop([&] {
      usb_binding_.emplace(loop_.dispatcher(), std::move(usb_endpoints->server), &usb_server_,
                           fidl::kIgnoreBindingClosure);
      composite_binding_.emplace(loop_.dispatcher(), std::move(composite_endpoints->server),
                                 &composite_server_, fidl::kIgnoreBindingClosure);
    });
    usb_client_end_ = std::move(usb_endpoints->client);
    composite_client_end_ = std::move(composite_endpoints->client);
  }

  void TearDown() override {
    usb_client_end_.reset();
    composite_client_end_.reset();
    if (loop_started_) {
      RunOnLoop([&] {
        usb_binding_.reset();
        composite_binding_.reset();
      });
    }
    loop_.Shutdown();
  }

 protected:
  template <typename Fn>
  void RunOnLoop(Fn&& fn) {
    sync_completion_t done;
    ASSERT_OK(async::PostTask(loop_.dispatcher(), [&] {
      fn();
      sync_completion_signal(&done);
    }));
    sync_completion_wait(&done, ZX_TIME_INFINITE);
  }

  void CloseUsbServer() {
    RunOnLoop([&] { usb_binding_.reset(); });
  }

  template <typename T>
  void SetOwnedDescriptors(const T& descs) {
    const auto* raw = reinterpret_cast<const uint8_t*>(&descs);
    RunOnLoop(
        [&] { usb_server_.set_owned_descriptors(std::vector<uint8_t>(raw, raw + sizeof(T))); });
  }

  template <typename T>
  void SetConfigDescriptors(const T& descs) {
    const auto* raw = reinterpret_cast<const uint8_t*>(&descs);
    RunOnLoop(
        [&] { usb_server_.set_config_descriptors(std::vector<uint8_t>(raw, raw + sizeof(T))); });
  }

  static usb_interface_info_descriptor_t MakeInterface(uint8_t number, uint8_t alt, uint8_t num_eps,
                                                       fdescriptor::UsbClass intf_class,
                                                       uint8_t sub_class = 0) {
    return {
        .b_length = sizeof(usb_interface_info_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = number,
        .b_alternate_setting = alt,
        .b_num_endpoints = num_eps,
        .b_interface_class = fidl::ToUnderlying(intf_class),
        .b_interface_sub_class = sub_class,
    };
  }

  static usb_endpoint_info_descriptor_t MakeBulkEndpoint(uint8_t addr) {
    return {
        .b_length = sizeof(usb_endpoint_info_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = addr,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 512,
    };
  }

  void SetSampleDescriptors() {
    struct __PACKED {
      usb_interface_info_descriptor_t intf0;
      usb_endpoint_info_descriptor_t ep0;
      usb_interface_info_descriptor_t intf0_alt1;
    } owned = {
        .intf0 = MakeInterface(0, 0, 1, fdescriptor::UsbClass::kAudio, 1),
        .ep0 = MakeBulkEndpoint(0x81),
        .intf0_alt1 = MakeInterface(0, 1, 0, fdescriptor::UsbClass::kAudio, 1),
    };
    struct __PACKED {
      usb_configuration_descriptor_t config;
      usb_interface_info_descriptor_t intf0;
      usb_endpoint_info_descriptor_t ep0;
      usb_interface_info_descriptor_t intf0_alt1;
      usb_interface_info_descriptor_t intf1;
      usb_endpoint_info_descriptor_t ep1;
      usb_interface_info_descriptor_t intf1_alt1;
      usb_interface_assoc_descriptor_t iad;
      usb_interface_info_descriptor_t intf2;
      usb_endpoint_info_descriptor_t ep2;
      usb_interface_info_descriptor_t intf3;
    } config = {
        .config = {
            .b_length = sizeof(usb_configuration_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
            .w_total_length = sizeof(config),
            .b_num_interfaces = 4,
            .b_configuration_value = 7,
        },
        .intf0 = owned.intf0,
        .ep0 = owned.ep0,
        .intf0_alt1 = owned.intf0_alt1,
        .intf1 = MakeInterface(1, 0, 1, fdescriptor::UsbClass::kAudio, 2),
        .ep1 = MakeBulkEndpoint(0x82),
        .intf1_alt1 = MakeInterface(1, 1, 0, fdescriptor::UsbClass::kAudio, 2),
        .iad = {
            .b_length = sizeof(usb_interface_assoc_descriptor_t),
            .b_descriptor_type =
                fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
            .b_first_interface = 2,
            .b_interface_count = 1,
        },
        .intf2 = MakeInterface(2, 0, 1, fdescriptor::UsbClass::kCdc),
        .ep2 = MakeBulkEndpoint(0x83),
        .intf3 = MakeInterface(3, 0, 0, fdescriptor::UsbClass::kAudio),
    };
    RunOnLoop([&] { usb_server_.set_configuration(7); });
    SetOwnedDescriptors(owned);
    SetConfigDescriptors(config);
  }

  async::Loop loop_{&kAsyncLoopConfigNeverAttachToThread};
  bool loop_started_ = false;
  FakeUsbServer usb_server_;
  FakeUsbCompositeServer composite_server_;
  std::optional<fidl::ServerBinding<fusb::Usb>> usb_binding_;
  std::optional<fidl::ServerBinding<fcomposite::Composite>> composite_binding_;
  fidl::ClientEnd<fusb::Usb> usb_client_end_;
  fidl::ClientEnd<fcomposite::Composite> composite_client_end_;
};

TEST_F(UsbCompositeHelperTest, InvalidArgsRejected) {
  EXPECT_EQ(
      usb::ClaimAdditionalInterfaces(fidl::UnownedClientEnd<fusb::Usb>(ZX_HANDLE_INVALID),
                                     composite_client_end_.borrow(),
                                     [](const usb_interface_info_descriptor_t&) { return true; })
          .status_value(),
      ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(usb::ClaimAdditionalInterfaces(
                usb_client_end_.borrow(),
                fidl::UnownedClientEnd<fcomposite::Composite>(ZX_HANDLE_INVALID),
                [](const usb_interface_info_descriptor_t&) { return true; })
                .status_value(),
            ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(usb::ClaimAdditionalInterfaces(usb_client_end_.borrow(), composite_client_end_.borrow(),
                                           nullptr)
                .status_value(),
            ZX_ERR_INVALID_ARGS);
}

TEST_F(UsbCompositeHelperTest, NoSubsequentInterfaces) {
  const usb_interface_info_descriptor_t intf0 = MakeInterface(0, 0, 0, fdescriptor::UsbClass::kHid);
  struct __PACKED {
    usb_configuration_descriptor_t config;
    usb_interface_info_descriptor_t intf0;
  } config = {
      .config = {
          .b_length = sizeof(usb_configuration_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
          .w_total_length = sizeof(config),
          .b_num_interfaces = 1,
          .b_configuration_value = 1,
      },
      .intf0 = intf0,
  };
  SetOwnedDescriptors(intf0);
  SetConfigDescriptors(config);

  EXPECT_OK(
      usb::ClaimAdditionalInterfaces(usb_client_end_.borrow(), composite_client_end_.borrow(),
                                     [](const usb_interface_info_descriptor_t&) { return true; }));
  RunOnLoop([&] { EXPECT_TRUE(composite_server_.claimed().empty()); });
}

TEST_F(UsbCompositeHelperTest, MissingOwnedInterfaceReturnsInternal) {
  EXPECT_EQ(
      usb::ClaimAdditionalInterfaces(usb_client_end_.borrow(), composite_client_end_.borrow(),
                                     [](const usb_interface_info_descriptor_t&) { return true; })
          .status_value(),
      ZX_ERR_INTERNAL);

  const usb_interface_info_descriptor_t owned =
      MakeInterface(5, 0, 0, fdescriptor::UsbClass::kAudio);
  struct __PACKED {
    usb_configuration_descriptor_t config;
    usb_interface_info_descriptor_t intf0;
  } config = {
      .config = {
          .b_length = sizeof(usb_configuration_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
          .w_total_length = sizeof(config),
          .b_num_interfaces = 1,
          .b_configuration_value = 1,
      },
      .intf0 = MakeInterface(0, 0, 0, fdescriptor::UsbClass::kAudio),
  };
  SetOwnedDescriptors(owned);
  SetConfigDescriptors(config);

  EXPECT_EQ(
      usb::ClaimAdditionalInterfaces(usb_client_end_.borrow(), composite_client_end_.borrow(),
                                     [](const usb_interface_info_descriptor_t&) { return true; })
          .status_value(),
      ZX_ERR_INTERNAL);
  RunOnLoop([&] { EXPECT_TRUE(composite_server_.claimed().empty()); });
}

TEST_F(UsbCompositeHelperTest, UsbGetDescriptorsError) {
  RunOnLoop([&] { usb_server_.set_descriptors_status(ZX_ERR_IO); });
  EXPECT_EQ(
      usb::ClaimAdditionalInterfaces(usb_client_end_.borrow(), composite_client_end_.borrow(),
                                     [](const usb_interface_info_descriptor_t&) { return true; })
          .status_value(),
      ZX_ERR_IO);
  RunOnLoop([&] { EXPECT_TRUE(composite_server_.claimed().empty()); });
}

TEST_F(UsbCompositeHelperTest, UsbGetConfigurationDescriptorError) {
  SetSampleDescriptors();
  RunOnLoop([&] { usb_server_.set_config_status(ZX_ERR_INVALID_ARGS); });
  EXPECT_EQ(
      usb::ClaimAdditionalInterfaces(usb_client_end_.borrow(), composite_client_end_.borrow(),
                                     [](const usb_interface_info_descriptor_t&) { return true; })
          .status_value(),
      ZX_ERR_INVALID_ARGS);
  RunOnLoop([&] { EXPECT_TRUE(composite_server_.claimed().empty()); });
}

TEST_F(UsbCompositeHelperTest, UsbTransportClosed) {
  CloseUsbServer();
  EXPECT_EQ(
      usb::ClaimAdditionalInterfaces(usb_client_end_.borrow(), composite_client_end_.borrow(),
                                     [](const usb_interface_info_descriptor_t&) { return true; })
          .status_value(),
      ZX_ERR_PEER_CLOSED);
  RunOnLoop([&] { EXPECT_TRUE(composite_server_.claimed().empty()); });
}

TEST_F(UsbCompositeHelperTest, ClaimsAllConsecutiveAlt0Interfaces) {
  SetSampleDescriptors();

  EXPECT_OK(
      usb::ClaimAdditionalInterfaces(usb_client_end_.borrow(), composite_client_end_.borrow(),
                                     [](const usb_interface_info_descriptor_t&) { return true; }));
  RunOnLoop([&] {
    EXPECT_EQ(usb_server_.last_requested_config(), 7);
    EXPECT_EQ(composite_server_.claimed(), (std::vector<uint8_t>{1, 2, 3}));
  });
}

TEST_F(UsbCompositeHelperTest, ClaimsNonAscendingInterfaceNumbersInWireOrder) {
  const usb_interface_info_descriptor_t intf3 =
      MakeInterface(3, 0, 0, fdescriptor::UsbClass::kAudio);
  struct __PACKED {
    usb_configuration_descriptor_t config;
    usb_interface_info_descriptor_t intf0;
    usb_interface_info_descriptor_t intf3;
    usb_interface_info_descriptor_t intf1;
    usb_interface_info_descriptor_t intf2;
  } config = {
      .config = {
          .b_length = sizeof(usb_configuration_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
          .w_total_length = sizeof(config),
          .b_num_interfaces = 4,
          .b_configuration_value = 1,
      },
      .intf0 = MakeInterface(0, 0, 0, fdescriptor::UsbClass::kAudio),
      .intf3 = intf3,
      .intf1 = MakeInterface(1, 0, 0, fdescriptor::UsbClass::kAudio),
      .intf2 = MakeInterface(2, 0, 0, fdescriptor::UsbClass::kAudio),
  };
  SetOwnedDescriptors(intf3);
  SetConfigDescriptors(config);

  EXPECT_OK(
      usb::ClaimAdditionalInterfaces(usb_client_end_.borrow(), composite_client_end_.borrow(),
                                     [](const usb_interface_info_descriptor_t&) { return true; }));
  RunOnLoop([&] { EXPECT_EQ(composite_server_.claimed(), (std::vector<uint8_t>{1, 2})); });
}

TEST_F(UsbCompositeHelperTest, StopsWhenPredicateReturnsFalse) {
  SetSampleDescriptors();

  EXPECT_OK(usb::ClaimAdditionalInterfaces(
      usb_client_end_.borrow(), composite_client_end_.borrow(),
      [](const usb_interface_info_descriptor_t& intf) {
        return intf.b_interface_class == fidl::ToUnderlying(fdescriptor::UsbClass::kAudio);
      }));
  RunOnLoop([&] { EXPECT_EQ(composite_server_.claimed(), (std::vector<uint8_t>{1})); });
}

TEST_F(UsbCompositeHelperTest, StopsOnClaimDomainError) {
  SetSampleDescriptors();

  RunOnLoop([&] { composite_server_.set_claim_status(ZX_ERR_ALREADY_BOUND); });
  EXPECT_EQ(
      usb::ClaimAdditionalInterfaces(usb_client_end_.borrow(), composite_client_end_.borrow(),
                                     [](const usb_interface_info_descriptor_t&) { return true; })
          .status_value(),
      ZX_ERR_ALREADY_BOUND);
  RunOnLoop([&] { EXPECT_EQ(composite_server_.claimed(), (std::vector<uint8_t>{1})); });
}

TEST_F(UsbCompositeHelperTest, StopsOnClaimTransportClosure) {
  SetSampleDescriptors();

  RunOnLoop([&] { composite_server_.set_close_on_claim_interface(2); });
  EXPECT_EQ(
      usb::ClaimAdditionalInterfaces(usb_client_end_.borrow(), composite_client_end_.borrow(),
                                     [](const usb_interface_info_descriptor_t&) { return true; })
          .status_value(),
      ZX_ERR_PEER_CLOSED);
  RunOnLoop([&] { EXPECT_EQ(composite_server_.claimed(), (std::vector<uint8_t>{1, 2})); });
}

}  // namespace
