// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CONNECTIVITY_ETHERNET_DRIVERS_USB_CDC_ECM_USB_CDC_ECM_LIB_H_
#define SRC_CONNECTIVITY_ETHERNET_DRIVERS_USB_CDC_ECM_USB_CDC_ECM_LIB_H_

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fuchsia/hardware/ethernet/c/banjo.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/function.h>
#include <lib/sync/completion.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <lib/zx/result.h>
#include <threads.h>

#include <array>
#include <cstddef>
#include <cstdint>
#include <memory>
#include <span>
#include <vector>

#include <fbl/auto_lock.h>
#include <usb/cdc.h>
#include <usb/descriptors.h>

namespace usb_cdc_ecm {

class EcmEndpoint {
 public:
  explicit EcmEndpoint(const usb_endpoint_info_descriptor_t* desc)
      : addr(desc->b_endpoint_address), max_packet_size(desc->w_max_packet_size) {}

  uint8_t addr;
  uint16_t max_packet_size;
};

class EcmInterface {
 public:
  explicit EcmInterface(const usb_interface_info_descriptor_t* desc)
      : number(desc->b_interface_number), alternate_setting(desc->b_alternate_setting) {}
  uint8_t number;
  uint8_t alternate_setting;
};

using MacAddress = std::array<uint8_t, ETH_MAC_SIZE>;

class UsbCdcDescriptorParser {
 public:
  using StringDescriptorReader =
      fit::function<zx::result<std::vector<uint8_t>>(uint8_t string_index, size_t max_len)>;

  static zx::result<UsbCdcDescriptorParser> Parse(
      fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb);
  static zx::result<UsbCdcDescriptorParser> Parse(std::span<const uint8_t> descriptors,
                                                  StringDescriptorReader read_string_descriptor);

  EcmEndpoint GetInterruptEndpoint() const { return int_ep_; }
  EcmEndpoint GetTxEndpoint() const { return tx_ep_; }
  EcmEndpoint GetRxEndpoint() const { return rx_ep_; }

  EcmInterface GetDefaultInterface() const { return default_ifc_; }
  EcmInterface GetDataInterface() const { return data_ifc_; }
  EcmInterface GetCommInterface() const { return comm_ifc_; }

  uint16_t GetMtu() const { return mtu_; }
  MacAddress GetMacAddress() const { return mac_addr_; }

 private:
  explicit UsbCdcDescriptorParser(EcmEndpoint int_ep, EcmEndpoint tx_ep, EcmEndpoint rx_ep,
                                  EcmInterface default_ifc, EcmInterface data_ifc,
                                  EcmInterface comm_ifc, uint16_t mtu, MacAddress mac_addr)
      : int_ep_(int_ep),
        tx_ep_(tx_ep),
        rx_ep_(rx_ep),
        default_ifc_(default_ifc),
        data_ifc_(data_ifc),
        comm_ifc_(comm_ifc),
        mtu_(mtu),
        mac_addr_(mac_addr) {}

  static constexpr uint16_t kCdcSupportedVersion = 0x0110; /* 1.10 */

  // MAC address is stored in a string descriptor in UTF-16 format, so we get one byte of
  // address for each 32 bits of text.
  static constexpr size_t kExpectedStringSize =
      sizeof(usb_string_descriptor_t) + ETH_MAC_SIZE * sizeof(uint32_t);

  static zx::result<MacAddress> ParseMacAddress(
      const StringDescriptorReader& read_string_descriptor,
      const usb_cs_ethernet_interface_descriptor_t* desc);

  EcmEndpoint int_ep_;
  EcmEndpoint tx_ep_;
  EcmEndpoint rx_ep_;

  EcmInterface default_ifc_;
  EcmInterface data_ifc_;
  EcmInterface comm_ifc_;

  uint16_t mtu_;
  MacAddress mac_addr_;
};

}  // namespace usb_cdc_ecm

#endif  // SRC_CONNECTIVITY_ETHERNET_DRIVERS_USB_CDC_ECM_USB_CDC_ECM_LIB_H_
