// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/network/mdns/service/common/mdns_addresses.h"

#include <lib/syslog/cpp/macros.h>

#include <algorithm>
#include <cstdint>

namespace mdns {

// static
const inet::IpPort MdnsAddresses::kMdnsPort = inet::IpPort::From_uint16_t(5353);

// static
const inet::IpAddress MdnsAddresses::kV4MulticastAddress(224, 0, 0, 251);

// static
const inet::IpAddress MdnsAddresses::kV6MulticastAddress(0xff02, 0xfb);

// static
bool MdnsAddresses::IsValidProxyHostAddress(const inet::IpAddress& address) {
  if (!address.is_valid() || address.is_loopback() || address.is_link_local()) {
    return false;
  }

  const uint8_t* bytes = address.as_bytes();
  if (address.is_v4()) {
    // Reject unspecified / "this network" (0.0.0.0/8, RFC 1122), multicast (224.0.0.0/4,
    // RFC 5771), and reserved (240.0.0.0/4, RFC 1112, including limited broadcast
    // 255.255.255.255).
    return bytes[0] != 0 && bytes[0] < 224;
  }

  FX_DCHECK(address.is_v6());
  // Reject multicast (ff00::/8, RFC 4291) and deprecated site-local (fec0::/10, RFC 3879).
  if (bytes[0] == 0xff ||
      (bytes[0] == 0xfe && (static_cast<unsigned>(bytes[1]) & 0xc0u) == 0xc0u)) {
    return false;
  }

  // Reject IPv4-mapped (::ffff:0:0/96, RFC 4291).
  if (address.is_mapped_from_v4()) {
    return false;
  }

  const auto is_zero = [](uint8_t byte) { return byte == 0; };

  // Reject ::/96, which covers unspecified (::), loopback (::1), and deprecated IPv4-compatible
  // IPv6 addresses (RFC 4291).
  if (std::all_of(bytes, bytes + 12, is_zero)) {
    return false;
  }

  // Reject IPv4-translated (::ffff:0:0:0/96, RFC 2765).
  if (std::all_of(bytes, bytes + 8, is_zero) && bytes[8] == 0xff && bytes[9] == 0xff &&
      bytes[10] == 0 && bytes[11] == 0) {
    return false;
  }

  // Reject discard-only (100::/64, RFC 6666).
  if (bytes[0] == 0x01 && std::all_of(bytes + 1, bytes + 8, is_zero)) {
    return false;
  }

  return true;
}

}  // namespace mdns
