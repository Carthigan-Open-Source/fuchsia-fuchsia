// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/network/mdns/service/services/proxy_host_publisher_service_impl.h"

#include <lib/syslog/cpp/macros.h>

#include "src/connectivity/network/mdns/service/common/mdns_addresses.h"
#include "src/connectivity/network/mdns/service/common/mdns_names.h"
#include "src/connectivity/network/mdns/service/common/type_converters.h"
#include "src/connectivity/network/mdns/service/encoding/dns_formatting.h"

namespace mdns {

ProxyHostPublisherServiceImpl::ProxyHostPublisherServiceImpl(
    Mdns& mdns, fidl::InterfaceRequest<fuchsia::net::mdns::ProxyHostPublisher> request,
    fit::closure deleter)
    : ServiceImplBase<fuchsia::net::mdns::ProxyHostPublisher>(mdns, std::move(request),
                                                              std::move(deleter)) {}

void ProxyHostPublisherServiceImpl::PublishProxyHost(
    std::string host, std::vector<fuchsia::net::IpAddress> addresses,
    fuchsia::net::mdns::ProxyHostPublicationOptions options,
    fidl::InterfaceRequest<fuchsia::net::mdns::ServiceInstancePublisher> request,
    PublishProxyHostCallback callback) {
  DnsName host_name(std::move(host));
  if (!MdnsNames::IsValidHostName(host_name)) {
    FX_LOGS(ERROR) << "PublishProxyHost called with invalid host name " << host_name
                   << ", closing connection.";
    Quit(ZX_ERR_INVALID_ARGS);
    return;
  }

  std::vector<inet::IpAddress> inet_addresses;
  inet_addresses.reserve(addresses.size());
  for (const auto& fidl_address : addresses) {
    if (fidl_address.Which() == fuchsia::net::IpAddress::Tag::Invalid) {
      FX_LOGS(ERROR) << "PublishProxyHost called with invalid address for host " << host_name
                     << ", closing connection.";
      Quit(ZX_ERR_INVALID_ARGS);
      return;
    }

    inet::IpAddress inet_address(fidl_address);
    if (!MdnsAddresses::IsValidProxyHostAddress(inet_address)) {
      FX_LOGS(ERROR) << "PublishProxyHost called with disallowed address " << inet_address
                     << " for host " << host_name << ", closing connection.";
      Quit(ZX_ERR_INVALID_ARGS);
      return;
    }

    inet_addresses.push_back(inet_address);
  }

  Media media = options.has_media() ? fidl::To<Media>(options.media()) : Media::kBoth;
  IpVersions ip_versions =
      options.has_ip_versions() ? fidl::To<IpVersions>(options.ip_versions()) : IpVersions::kBoth;
  if (options.has_perform_probe() && !options.perform_probe()) {
    // Always probe for FIDL-initiated proxy host publications so clients cannot bypass RFC 6762
    // conflict resolution and claim a host name already in use on the subnet.
    FX_LOGS(WARNING) << "PublishProxyHost called with perform_probe=false for host " << host_name
                     << "; ignoring and probing anyway.";
  }

  auto host_publisher = new HostPublisher(callback.share(), mdns(), host_name, inet_addresses,
                                          media, ip_versions, std::move(request));

  if (!mdns().PublishHost(host_name, std::move(inet_addresses), media, ip_versions,
                          /*perform_probe=*/true, host_publisher)) {
    delete host_publisher;
    callback(fpromise::error(fuchsia::net::mdns::PublishProxyHostError::ALREADY_PUBLISHED_LOCALLY));
    return;
  }
}

//////////////////////////////////////////////////////////////////////////////////////////////////
// ProxyHostPublisherServiceImpl::HostPublisher definitions

ProxyHostPublisherServiceImpl::HostPublisher::HostPublisher(
    PublishProxyHostCallback callback, Mdns& mdns, DnsName host_name,
    std::vector<inet::IpAddress> addresses, Media media, IpVersions ip_versions,
    fidl::InterfaceRequest<fuchsia::net::mdns::ServiceInstancePublisher> request)
    : callback_(std::move(callback)),
      mdns_(mdns),
      host_name_(std::move(host_name)),
      addresses_(std::move(addresses)),
      media_(media),
      ip_versions_(ip_versions),
      request_(std::move(request)) {}

void ProxyHostPublisherServiceImpl::HostPublisher::ReportSuccess(bool success) {
  if (!callback_) {
    return;
  }

  if (!success) {
    callback_(
        fpromise::error(fuchsia::net::mdns::PublishProxyHostError::ALREADY_PUBLISHED_ON_SUBNET));
    callback_ = nullptr;
    delete this;
    return;
  }

  instance_publisher_service_ = std::make_unique<ServiceInstancePublisherServiceImpl>(
      mdns_, std::move(host_name_), std::move(addresses_), media_, ip_versions_,
      std::move(request_), [this]() { delete this; });

  callback_(fpromise::ok());
  callback_ = nullptr;
}

}  // namespace mdns
