// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_USB_COMPOSITE_TEST_HELPER_H_
#define SRC_DEVICES_USB_DRIVERS_USB_COMPOSITE_TEST_HELPER_H_

#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/test_base.h>
#include <fuchsia/hardware/usb/cpp/banjo-mock.h>

#include <cstring>
#include <vector>

#include <fbl/auto_lock.h>
#include <fbl/mutex.h>

// Some test utilities in "fuchsia/hardware/usb/function/cpp/banjo-mock.h" expect the following
// operators to be implemented.
inline bool operator==(const usb_request_complete_callback_t& lhs,
                       const usb_request_complete_callback_t& rhs) {
  // Comparison of these struct is not useful. Return true always.
  return true;
}

inline bool operator==(const usb_ss_ep_comp_descriptor_t& lhs,
                       const usb_ss_ep_comp_descriptor_t& rhs) {
  return memcmp(&lhs, &rhs, sizeof(lhs)) == 0;
}

inline bool operator==(const usb_endpoint_descriptor_t& lhs, const usb_endpoint_descriptor_t& rhs) {
  return memcmp(&lhs, &rhs, sizeof(lhs)) == 0;
}

inline bool operator==(const usb_request_t& lhs, const usb_request_t& rhs) {
  // Only comparing endpoint address. Use ExpectCallWithMatcher for more specific
  // comparisons.
  return lhs.header.ep_address == rhs.header.ep_address;
}

namespace usb_composite {

class MockUsb : public ddk::MockUsb {
 public:
  zx_status_t UsbEnableEndpoint(const usb_endpoint_descriptor_t* ep_desc,
                                const usb_ss_ep_comp_descriptor_t* ss_com_desc,
                                bool enable) override {
    std::tuple<zx_status_t> ret = mock_enable_endpoint_.Call(
        ep_desc ? *ep_desc : usb_endpoint_descriptor_t{},
        ss_com_desc ? *ss_com_desc : usb_ss_ep_comp_descriptor_t{}, enable);
    return std::get<0>(ret);
  }
};

class FakeUsbFidlServer : public fidl::testing::TestBase<fuchsia_hardware_usb::Usb> {
 public:
  void ConnectToEndpoint(ConnectToEndpointRequest& request,
                         ConnectToEndpointCompleter::Sync& completer) override {
    {
      fbl::AutoLock lock(&lock_);
      connected_endpoints_.push_back(request.ep_addr());
    }
    completer.Reply(fit::ok());
  }
  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_hardware_usb::Usb> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

  fidl::ProtocolHandler<fuchsia_hardware_usb::Usb> CreateHandler(async_dispatcher_t* dispatcher) {
    return bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure);
  }

  std::vector<uint8_t> TakeConnectedEndpoints() {
    fbl::AutoLock lock(&lock_);
    std::vector<uint8_t> result = std::move(connected_endpoints_);
    connected_endpoints_.clear();
    return result;
  }

 private:
  fbl::Mutex lock_;
  std::vector<uint8_t> connected_endpoints_ __TA_GUARDED(lock_);
  fidl::ServerBindingGroup<fuchsia_hardware_usb::Usb> bindings_;
};

}  // namespace usb_composite

#endif  // SRC_DEVICES_USB_DRIVERS_USB_COMPOSITE_TEST_HELPER_H_
