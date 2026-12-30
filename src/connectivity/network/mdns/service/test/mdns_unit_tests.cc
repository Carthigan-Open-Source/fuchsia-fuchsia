// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <algorithm>
#include <iostream>
#include <optional>

#include "src/connectivity/network/mdns/service/common/formatters.h"
#include "src/connectivity/network/mdns/service/common/mdns_addresses.h"
#include "src/connectivity/network/mdns/service/common/type_converters.h"
#include "src/connectivity/network/mdns/service/encoding/dns_formatting.h"
#include "src/connectivity/network/mdns/service/mdns.h"
#include "src/connectivity/network/mdns/service/services/host_name_resolver_service_impl.h"
#include "src/connectivity/network/mdns/service/services/mdns_deprecated_service_impl.h"
#include "src/connectivity/network/mdns/service/services/proxy_host_publisher_service_impl.h"
#include "src/lib/testing/loop_fixture/real_loop_fixture.h"

namespace fidl {

template <>
struct TypeConverter<fuchsia::net::IpAddress, inet::IpAddress> {
  static fuchsia::net::IpAddress Convert(const inet::IpAddress& value) {
    return static_cast<fuchsia::net::IpAddress>(value);
  }
};

}  // namespace fidl

namespace mdns::test {

const DnsName kHostName("fuchsia-1234-5678-9abc");
const DnsName kLocalHostFullName("fuchsia-1234-5678-9abc.local.");
const DnsName kAltHostFullName("123456789ABC.local.");
const DnsName kServiceName("_yardapult._tcp.");
const DnsName kServiceFullName("_yardapult._tcp.local.");
const DnsLabel kInstanceName("my");
const DnsName kInstanceFullName("my._yardapult._tcp.local.");
static const ReplyAddress kReplyAddress({192, 168, 78, 9, inet::IpPort::From_uint16_t(5353)},
                                        {192, 168, 1, 1}, 1, Media::kWired, IpVersions::kBoth);
const DnsName kProxyHostName("test_proxy_host_name");
const DnsName kProxyHostFullName("test_proxy_host_name.local.");
const std::vector<inet::IpAddress> kAddresses{inet::IpAddress(192, 168, 1, 200),
                                              inet::IpAddress(192, 168, 1, 201)};
const inet::IpPort kPort = inet::IpPort::From_uint16_t(5353);

bool DefaultCacheFlush(DnsType type);

// Unit tests for the |Mdns| class.
class MdnsUnitTests : public gtest::RealLoopFixture, public Mdns::Transceiver {
 public:
  MdnsUnitTests() : under_test_(*this) {}

  //  Mdns::Transceiver implementation.
  void SetVerbose(bool verbose) override {}

  void Start(fuchsia::net::interfaces::WatcherPtr watcher, fit::closure link_change_callback,
             InboundMessageCallback inbound_message_callback,
             InterfaceTransceiverCreateFunction transceiver_factory) override {
    start_called_ = true;
    link_change_callback_ = std::move(link_change_callback);
    inbound_message_callback_ = std::move(inbound_message_callback);
  }

  void Stop() override { stop_called_ = true; }

  bool HasInterfaces() override { return has_interfaces_; }

  void SendMessages(
      std::unordered_map<ReplyAddress, Mdns::DnsMessageBuilder, Mdns::ReplyAddressHash> messages)
      override {
    if (messages.empty()) {
      return;
    }
    send_message_called_ = true;
    send_message_message_ = DnsMessage();
    messages.begin()->second.Build(send_message_message_);
    send_message_reply_address_ = messages.begin()->first;
  }

  void LogTraffic() override {}

  std::vector<HostAddress> LocalHostAddresses() override { return local_host_addresses_; }

 protected:
  // The |Mdns| instance under test.
  Mdns& under_test() { return under_test_; }

  // Sets the value returned by |Mdns::Transceiver::HasInterfaces|.
  void SetHasInterfaces(bool has_interfaces) { has_interfaces_ = has_interfaces; }

  // Sets the value returned by |Mdns::Transceiver::LocalHostAddresses|.
  void SetLocalHostAddresses(std::vector<HostAddress> addresses) {
    local_host_addresses_ = std::move(addresses);
  }

  // Whether |Mdns::Transceiver::Start| has been called.
  bool start_called() const { return start_called_; }

  // Whether |Mdns::Transceiver::Stop| has been called.
  bool stop_called() const { return stop_called_; }

  // Whether |Mdns::Transceiver::SendMessage| has been called.
  bool send_message_called() const { return send_message_called_; }

  // Whether |Mdns::Transceiver::SendMessage| has been called and resets the flag.
  bool get_and_clear_send_message_called() {
    bool result = send_message_called_;
    send_message_called_ = false;
    return result;
  }

  void ExpectSendMessageNotCalled() { EXPECT_FALSE(get_and_clear_send_message_called()); }

  DnsMessage ExpectSendMessageCalled(const ReplyAddress& reply_address) {
    EXPECT_TRUE(send_message_called_);
    EXPECT_EQ(reply_address, send_message_reply_address_);
    send_message_called_ = false;
    return std::move(send_message_message_);
  }

  // Whether the ready callback has been called by the unit under test.
  bool ready() const { return ready_; }

  // Starts the |Mdns| instance under test.
  void Start(bool perform_address_probe, std::vector<DnsName> alt_services = {}) {
    under_test_.Start(
        nullptr, kHostName, perform_address_probe, [this]() { ready_ = true; },
        std::move(alt_services));
    EXPECT_TRUE(start_called_);
    EXPECT_TRUE(link_change_callback_);
    EXPECT_TRUE(inbound_message_callback_);
    EXPECT_FALSE(stop_called_);
    EXPECT_TRUE(perform_address_probe || !has_interfaces_ || ready_);
  }

  // Simulates receipt of a message via the transceiver.
  void ReceiveMessage(std::unique_ptr<DnsMessage> message, const ReplyAddress& reply_address) {
    EXPECT_TRUE(inbound_message_callback_);
    inbound_message_callback_(std::move(message), reply_address);
  }

  // Makes an address resource.
  std::shared_ptr<DnsResource> MakeAddressResource(const DnsName& host_full_name,
                                                   const inet::IpAddress& address) {
    std::shared_ptr<DnsResource> resource;

    if (address.is_v4()) {
      resource = std::make_shared<DnsResource>(host_full_name, DnsType::kA);
      resource->a_.address_.address_ = address;
    } else {
      resource = std::make_shared<DnsResource>(host_full_name, DnsType::kAaaa);
      resource->aaaa_.address_.address_ = address;
    }

    return resource;
  }

  // Simulates the receipt of a typical query response (with PTR, SRC and A resources).
  void ReceivePtrQueryResponse() { ReceivePtrQueryResponseForInstance(kInstanceFullName); }

  // Simulates the receipt of a query response for |instance_full_name|.
  void ReceivePtrQueryResponseForInstance(const DnsName& instance_full_name) {
    auto message = std::make_unique<DnsMessage>();
    auto ptr_resource = std::make_shared<DnsResource>(kServiceFullName, DnsType::kPtr);
    ptr_resource->time_to_live_ = DnsResource::kShortTimeToLive;
    ptr_resource->ptr_.pointer_domain_name_ = instance_full_name;
    message->answers_.push_back(ptr_resource);

    auto srv_resource = std::make_shared<DnsResource>(instance_full_name, DnsType::kSrv);
    srv_resource->time_to_live_ = DnsResource::kShortTimeToLive;
    srv_resource->srv_.priority_ = 0;
    srv_resource->srv_.weight_ = 0;
    srv_resource->srv_.port_ = inet::IpPort::From_uint16_t(5353);
    srv_resource->srv_.target_ = kLocalHostFullName;
    message->additionals_.push_back(srv_resource);

    message->additionals_.push_back(
        MakeAddressResource(kLocalHostFullName, inet::IpAddress(192, 168, 66, 6)));

    message->header_.SetResponse(true);
    message->header_.SetAuthoritativeAnswer(true);
    message->UpdateCounts();

    ReceiveMessage(std::move(message), kReplyAddress);
  }

  // Simulates the receipt of a query.
  void ReceiveQuery(const DnsName& name, DnsType type, ReplyAddress sender_address) {
    auto message = std::make_unique<DnsMessage>();
    auto ptr_question = std::make_shared<DnsQuestion>(name, type);
    message->questions_.push_back(ptr_question);
    message->UpdateCounts();

    ReceiveMessage(std::move(message), sender_address);
  }

  // Expects that |message| contains a resource in |section| with the given parameters and returns
  // it.
  std::shared_ptr<DnsResource> ExpectResource(DnsMessage& message, MdnsResourceSection section,
                                              const DnsName& name, DnsType type,
                                              DnsClass dns_class = DnsClass::kIn) {
    return ExpectResource(message, section, name, type, dns_class, DefaultCacheFlush(type));
  }
  std::shared_ptr<DnsResource> ExpectResource(DnsMessage& message, MdnsResourceSection section,
                                              const DnsName& name, DnsType type, DnsClass dns_class,
                                              bool cache_flush) {
    auto extracted = ExtractResources(1, message, section, name, type, dns_class, cache_flush);

    EXPECT_FALSE(extracted.empty()) << "No matching resource with name " << name << " and type "
                                    << type << " in section " << section << " of message.";
    return extracted.empty() ? nullptr : std::move(extracted.front());
  }

  // Expects that |message| contains one or more resources in |section| with the given parameters
  // and returns them.
  std::vector<std::shared_ptr<DnsResource>> ExpectResources(DnsMessage& message,
                                                            MdnsResourceSection section,
                                                            const DnsName& name, DnsType type,
                                                            DnsClass dns_class = DnsClass::kIn,
                                                            bool cache_flush = false) {
    auto extracted = ExtractResources(std::numeric_limits<size_t>::max(), message, section, name,
                                      type, dns_class, cache_flush);
    EXPECT_FALSE(extracted.empty()) << "No matching resource with name " << name << " and type "
                                    << type << " in section " << section << " of message.";
    return extracted;
  }

  // Expects that |message| contains resources for |addresses| in |section|.
  void ExpectAddresses(DnsMessage& message, MdnsResourceSection section,
                       const DnsName& host_full_name,
                       const std::vector<inet::IpAddress>& addresses) {
    bool expect_invalid = false;
    bool expect_v4 = false;
    bool expect_v6 = false;
    for (const auto& address : addresses) {
      if (!address.is_valid()) {
        expect_invalid = true;
      } else if (address.is_v4()) {
        expect_v4 = true;
      } else {
        expect_v6 = true;
      }
    }

    if (expect_invalid) {
      auto resources = ExpectResources(message, section, host_full_name, DnsType::kA);
      for (const auto& address : addresses) {
        if (address.is_valid()) {
          ExpectAddress(resources, address);
        }
      }
    }

    if (expect_v4) {
      auto resources = ExpectResources(message, section, host_full_name, DnsType::kA);
      for (const auto& address : addresses) {
        if (address.is_v4()) {
          ExpectAddress(resources, address);
        }
      }
    }

    if (expect_v6) {
      auto resources = ExpectResources(message, section, host_full_name, DnsType::kAaaa);
      for (const auto& address : addresses) {
        if (address.is_v6()) {
          ExpectAddress(resources, address);
        }
      }
    }
  }

  // Expect that |address| appears in |resources| and remove it.
  void ExpectAddress(std::vector<std::shared_ptr<DnsResource>>& resources,
                     const inet::IpAddress& address) {
    for (auto i = resources.begin(); i != resources.end(); ++i) {
      if ((*i)->a_.address_.address_ == address) {
        resources.erase(i);
        return;
      }
    }

    EXPECT_TRUE(false) << "No matching address " << address;
  }

  // Expects that |message| contains no questions or resources.
  void ExpectNoOtherQuestionOrResource(DnsMessage& message) {
    EXPECT_TRUE(message.questions_.empty());
    EXPECT_TRUE(message.answers_.empty());
    EXPECT_TRUE(message.authorities_.empty());
    EXPECT_TRUE(message.additionals_.empty());
  }

 private:
  // Removes and returns at most |max| resources in |section| with the given parameters.
  std::vector<std::shared_ptr<DnsResource>> ExtractResources(size_t max, DnsMessage& message,
                                                             MdnsResourceSection section,
                                                             const DnsName& name, DnsType type,
                                                             DnsClass dns_class = DnsClass::kIn,
                                                             bool cache_flush = true) {
    std::vector<std::shared_ptr<DnsResource>>* collection;
    switch (section) {
      case MdnsResourceSection::kAnswer:
        collection = &message.answers_;
        break;
      case MdnsResourceSection::kAuthority:
        collection = &message.authorities_;
        break;
      case MdnsResourceSection::kAdditional:
        collection = &message.additionals_;
        break;
      case MdnsResourceSection::kExpired:
        EXPECT_TRUE(false);
        return std::vector<std::shared_ptr<DnsResource>>();
    }

    std::vector<std::shared_ptr<DnsResource>> result;
    for (auto i = collection->begin(); i != collection->end();) {
      if ((*i)->name_ == name && (*i)->type_ == type && (*i)->class_ == dns_class &&
          (*i)->cache_flush_ == cache_flush) {
        result.push_back(std::move(*i));
        i = collection->erase(i);
        if (result.size() == max) {
          return result;
        }
      } else {
        ++i;
      }
    }

    return result;
  }

  Mdns under_test_;
  bool has_interfaces_ = false;
  std::vector<HostAddress> local_host_addresses_;
  bool start_called_ = false;
  bool stop_called_ = false;
  bool send_message_called_ = false;
  DnsMessage send_message_message_;
  ReplyAddress send_message_reply_address_;
  bool ready_ = false;
  fit::closure link_change_callback_;
  InboundMessageCallback inbound_message_callback_;
};

class Subscriber : public Mdns::Subscriber {
 public:
  Subscriber() {}

  // Mdns::Subscriber implementation.
  void InstanceDiscovered(const DnsName& service, const DnsLabel& instance,
                          const std::vector<inet::SocketAddress>& addresses,
                          const std::vector<std::vector<uint8_t>>& text, uint16_t srv_priority,
                          uint16_t srv_weight, const DnsName& target) override {
    instance_discovered_called_ = true;
  }

  void InstanceChanged(const DnsName& service, const DnsLabel& instance,
                       const std::vector<inet::SocketAddress>& addresses,
                       const std::vector<std::vector<uint8_t>>& text, uint16_t srv_priority,
                       uint16_t srv_weight, const DnsName& target) override {}

  void InstanceLost(const DnsName& service, const DnsLabel& instance) override {}

  void Query(DnsType type_queried) override {}

  // Indicates whether the subscriber's 'instance discovered' callback was called, resetting the
  // indication if it was.
  bool InstanceDiscoveredCalled() {
    bool result = instance_discovered_called_;
    instance_discovered_called_ = false;
    return result;
  }

 private:
  bool instance_discovered_called_ = false;
};

// Responds synchronously to |GetPublication| with publication.
class Publisher : public Mdns::Publisher {
 public:
  Publisher() {}

  // Mdns::Publisher implementation.
  void ReportSuccess(bool success) override {}

  void GetPublication(PublicationCause publication_cause, const DnsLabel& subtype,
                      const std::vector<inet::SocketAddress>& source_addresses,
                      fit::function<void(std::unique_ptr<Mdns::Publication>)> callback) override {
    callback(Mdns::Publication::Create(kPort, {}));
  }
};

// Responds synchronously to |GetPublication| with null.
class NonPublisher : public Mdns::Publisher {
 public:
  NonPublisher() {}

  // Mdns::Publisher implementation.
  void ReportSuccess(bool success) override {}

  void GetPublication(PublicationCause publication_cause, const DnsLabel& subtype,
                      const std::vector<inet::SocketAddress>& source_addresses,
                      fit::function<void(std::unique_ptr<Mdns::Publication>)> callback) override {
    callback(nullptr);
  }
};

// Responds asynchronously to |GetPublication|.
class AsyncPublisher : public Mdns::Publisher {
 public:
  AsyncPublisher() {}

  // Mdns::Publisher implementation.
  void ReportSuccess(bool success) override {}

  void GetPublication(PublicationCause publication_cause, const DnsLabel& subtype,
                      const std::vector<inet::SocketAddress>& source_addresses,
                      fit::function<void(std::unique_ptr<Mdns::Publication>)> callback) override {
    get_publication_callback_ = std::move(callback);
  }

  fit::function<void(std::unique_ptr<Mdns::Publication>)> get_publication_callback() {
    return std::move(get_publication_callback_);
  }

 private:
  fit::function<void(std::unique_ptr<Mdns::Publication>)> get_publication_callback_;
};

// Responds synchronously to |GetPublication| with publication.
class HostPublisher : public Mdns::HostPublisher {
 public:
  HostPublisher() {}

  // Mdns::HostPublisher implementation.
  void ReportSuccess(bool success) override {}
};

// Tests a subscription.
TEST_F(MdnsUnitTests, Subscribe) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  Subscriber subscriber;

  // Subscribe.
  under_test().SubscribeToService(kServiceName, Media::kBoth, IpVersions::kBoth, false, false,
                                  &subscriber);
  RunLoopUntilIdle();
  EXPECT_FALSE(subscriber.InstanceDiscoveredCalled());

  // Receive a response to the query.
  ReceivePtrQueryResponse();
  RunLoopUntilIdle();
  EXPECT_TRUE(subscriber.InstanceDiscoveredCalled());

  // Clean up.
  subscriber.Unsubscribe();
  under_test().Stop();
  RunLoopUntilIdle();
}

// Regression test for https://fxbug.dev/42132711.
TEST_F(MdnsUnitTests, Regression55116) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  Subscriber subscriber;

  // Subscribe.
  under_test().SubscribeToService(kServiceName, Media::kBoth, IpVersions::kBoth, false, false,
                                  &subscriber);
  RunLoopUntilIdle();
  EXPECT_FALSE(subscriber.InstanceDiscoveredCalled());

  // Unsubscribe.
  subscriber.Unsubscribe();
  RunLoopUntilIdle();

  // Subscribe again.
  under_test().SubscribeToService(kServiceName, Media::kBoth, IpVersions::kBoth, false, false,
                                  &subscriber);
  RunLoopUntilIdle();
  EXPECT_FALSE(subscriber.InstanceDiscoveredCalled());

  // Receive a response to the query.
  ReceivePtrQueryResponse();
  EXPECT_TRUE(subscriber.InstanceDiscoveredCalled());

  // Clean up.
  subscriber.Unsubscribe();
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests publish/unpublish logic.
TEST_F(MdnsUnitTests, PublishUnpublish) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  NonPublisher publisher0;
  NonPublisher publisher1;

  // Publish should work the first time.
  EXPECT_TRUE(under_test().PublishServiceInstance(kServiceName, kInstanceName, Media::kWired,
                                                  IpVersions::kBoth, /*perform_probe*/ false,
                                                  &publisher0));

  // A second attempt should fail.
  EXPECT_FALSE(under_test().PublishServiceInstance(kServiceName, kInstanceName, Media::kWired,
                                                   IpVersions::kBoth, /*perform_probe*/ false,
                                                   &publisher1));

  // We should be able to unpublish and publish again.
  publisher0.Unpublish();
  EXPECT_TRUE(under_test().PublishServiceInstance(kServiceName, kInstanceName, Media::kWired,
                                                  IpVersions::kBoth, /*perform_probe*/ false,
                                                  &publisher1));

  // Clean up.
  publisher1.Unpublish();
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that unpublishing works when an instance prober is running.
TEST_F(MdnsUnitTests, UnpublishDuringProbe) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  NonPublisher publisher;

  // Publish with probe and then immediately unpublish.
  EXPECT_TRUE(under_test().PublishServiceInstance(kServiceName, kInstanceName, Media::kWired,
                                                  IpVersions::kBoth, true, &publisher));
  publisher.Unpublish();
  RunLoopUntilIdle();

  // The prober may send one message immediately due to a random backoff delay that can be zero.
  (void)get_and_clear_send_message_called();

  // The prober sends a message within 250 ms, so wait 300 ms before checking that the prober isn't
  // sending anymore.
  RunLoopWithTimeout(zx::duration(zx::msec(300)));
  ExpectSendMessageNotCalled();

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests async SendMessage functionality.
TEST_F(MdnsUnitTests, AsyncSendMessage) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  AsyncPublisher publisher;

  // Publish should work the first time.
  EXPECT_TRUE(under_test().PublishServiceInstance(kServiceName, kInstanceName, Media::kWired,
                                                  IpVersions::kBoth, false, &publisher));

  // The publisher should get a |GetPublication| call immediately as part of initial announcement.
  auto callback = publisher.get_publication_callback();
  EXPECT_TRUE(callback);
  (void)get_and_clear_send_message_called();

  // We should see |SendMessage| happening immediately after the callback, which ensures that
  // asynchronous callbacks produce immediate results (https://fxbug.dev/42136066).
  callback(Mdns::Publication::Create(inet::IpPort::From_in_port_t(5353), {}));
  EXPECT_TRUE(get_and_clear_send_message_called());

  // Clean up.
  publisher.Unpublish();
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that a wired-only publisher multicasts to wired interfaces only.
TEST_F(MdnsUnitTests, PublishWiredOnly) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  Publisher publisher;

  // Publish wired-only.
  EXPECT_TRUE(under_test().PublishServiceInstance(kServiceName, kInstanceName, Media::kWired,
                                                  IpVersions::kBoth, false, &publisher));
  RunLoopUntilIdle();
  ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kWired, IpVersions::kBoth));

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that a wireless-only publisher multicasts to wireless interfaces only.
TEST_F(MdnsUnitTests, PublishWirelessOnly) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  Publisher publisher;

  // Publish wired-only.
  EXPECT_TRUE(under_test().PublishServiceInstance(kServiceName, kInstanceName, Media::kWireless,
                                                  IpVersions::kBoth, false, &publisher));
  RunLoopUntilIdle();
  ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kWireless, IpVersions::kBoth));

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that a wireless+wired publisher multicasts to all interfaces.
TEST_F(MdnsUnitTests, PublishBoth) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  Publisher publisher;

  // Publish wired-only.
  EXPECT_TRUE(under_test().PublishServiceInstance(kServiceName, kInstanceName, Media::kBoth,
                                                  IpVersions::kBoth, false, &publisher));
  RunLoopUntilIdle();
  ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kBoth, IpVersions::kBoth));

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that a IPv4-only publisher multicasts to IPv4 interfaces only.
TEST_F(MdnsUnitTests, PublishV4Only) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  Publisher publisher;

  // Publish wired-only.
  EXPECT_TRUE(under_test().PublishServiceInstance(kServiceName, kInstanceName, Media::kBoth,
                                                  IpVersions::kV4, false, &publisher));
  RunLoopUntilIdle();
  ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kBoth, IpVersions::kV4));

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that a IPv6-only publisher multicasts to IPv6 interfaces only.
TEST_F(MdnsUnitTests, PublishV6Only) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  Publisher publisher;

  // Publish wired-only.
  EXPECT_TRUE(under_test().PublishServiceInstance(kServiceName, kInstanceName, Media::kBoth,
                                                  IpVersions::kV6, false, &publisher));
  RunLoopUntilIdle();
  ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kBoth, IpVersions::kV6));

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that a publisher with non-default host name and addresses behaves properly.
TEST_F(MdnsUnitTests, PublishInstanceWithHostNameAndAddresses) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  Publisher publisher;

  EXPECT_TRUE(under_test().PublishServiceInstance(kProxyHostName, kAddresses, kServiceName,
                                                  kInstanceName, Media::kBoth, IpVersions::kBoth,
                                                  false, &publisher));
  RunLoopUntilIdle();
  auto message = ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kBoth, IpVersions::kBoth));

  auto resource =
      ExpectResource(message, MdnsResourceSection::kAnswer, kServiceFullName, DnsType::kPtr);
  EXPECT_EQ(kInstanceFullName, resource->ptr_.pointer_domain_name_);

  resource =
      ExpectResource(message, MdnsResourceSection::kAdditional, kInstanceFullName, DnsType::kSrv);
  EXPECT_EQ(0, resource->srv_.priority_);
  EXPECT_EQ(0, resource->srv_.weight_);
  EXPECT_EQ(kPort, resource->srv_.port_);
  EXPECT_EQ(kProxyHostFullName, resource->srv_.target_);

  resource =
      ExpectResource(message, MdnsResourceSection::kAdditional, kInstanceFullName, DnsType::kTxt);
  EXPECT_TRUE(resource->txt_.strings_.empty());

  ExpectAddresses(message, MdnsResourceSection::kAdditional, kProxyHostFullName, kAddresses);

  ExpectNoOtherQuestionOrResource(message);

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests |PublishHost|.
TEST_F(MdnsUnitTests, PublishHost) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  HostPublisher host_publisher;

  EXPECT_TRUE(under_test().PublishHost(kProxyHostName, kAddresses, Media::kBoth, IpVersions::kBoth,
                                       false, &host_publisher));
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  ReceiveQuery(kProxyHostFullName, DnsType::kA, kReplyAddress);
  RunLoopUntilIdle();
  auto message = ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kBoth, IpVersions::kBoth));
  ExpectAddresses(message, MdnsResourceSection::kAnswer, kProxyHostFullName, kAddresses);

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests |PublishHost| responding on wired-only.
TEST_F(MdnsUnitTests, PublishHostWiredOnly) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  HostPublisher host_publisher;

  EXPECT_TRUE(under_test().PublishHost(kProxyHostName, kAddresses, Media::kWired, IpVersions::kBoth,
                                       false, &host_publisher));
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  // Expect no response to wireless query.
  ReplyAddress sender_address0({192, 168, 78, 9, inet::IpPort::From_uint16_t(5353)},
                               {192, 168, 1, 1}, 1, Media::kWireless, IpVersions::kBoth);
  ReceiveQuery(kProxyHostFullName, DnsType::kA, sender_address0);
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  // Expect response to wired query.
  ReplyAddress sender_address1({192, 168, 78, 9, inet::IpPort::From_uint16_t(5353)},
                               {192, 168, 1, 1}, 1, Media::kWired, IpVersions::kBoth);
  ReceiveQuery(kProxyHostFullName, DnsType::kA, sender_address1);
  RunLoopUntilIdle();

  auto message = ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kWired, IpVersions::kBoth));
  ExpectAddresses(message, MdnsResourceSection::kAnswer, kProxyHostFullName, kAddresses);

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests |PublishHost| responding on wireless-only.
TEST_F(MdnsUnitTests, PublishHostWirelessOnly) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  HostPublisher host_publisher;

  EXPECT_TRUE(under_test().PublishHost(kProxyHostName, kAddresses, Media::kWireless,
                                       IpVersions::kBoth, false, &host_publisher));
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  // Expect no response to wired query.
  ReplyAddress sender_address0({192, 168, 78, 9, inet::IpPort::From_uint16_t(5353)},
                               {192, 168, 1, 1}, 1, Media::kWired, IpVersions::kBoth);
  ReceiveQuery(kProxyHostFullName, DnsType::kA, sender_address0);
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  // Expect response to wireless query.
  ReplyAddress sender_address1({192, 168, 78, 9, inet::IpPort::From_uint16_t(5353)},
                               {192, 168, 1, 1}, 1, Media::kWireless, IpVersions::kBoth);
  ReceiveQuery(kProxyHostFullName, DnsType::kA, sender_address1);
  RunLoopUntilIdle();

  auto message =
      ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kWireless, IpVersions::kBoth));
  ExpectAddresses(message, MdnsResourceSection::kAnswer, kProxyHostFullName, kAddresses);

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests |PublishHost| responding on IPv4 only.
TEST_F(MdnsUnitTests, PublishHostV4Only) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  HostPublisher host_publisher;

  EXPECT_TRUE(under_test().PublishHost(kProxyHostName, kAddresses, Media::kBoth, IpVersions::kV4,
                                       false, &host_publisher));
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  // Expect no response to an IPv6 query.
  ReplyAddress sender_address0({0xfe80, 9, inet::IpPort::From_uint16_t(5353)}, {0xfe80, 1}, 1,
                               Media::kBoth, IpVersions::kV6);
  ReceiveQuery(kProxyHostFullName, DnsType::kAaaa, sender_address0);
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  // Expect response to an IPv4 query.
  ReplyAddress sender_address1({192, 168, 78, 9, inet::IpPort::From_uint16_t(5353)},
                               {192, 168, 1, 1}, 1, Media::kBoth, IpVersions::kV4);
  ReceiveQuery(kProxyHostFullName, DnsType::kA, sender_address1);
  RunLoopUntilIdle();

  auto message = ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kBoth, IpVersions::kV4));
  ExpectAddresses(message, MdnsResourceSection::kAnswer, kProxyHostFullName, kAddresses);

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests |PublishHost| responding on IPv6 only.
TEST_F(MdnsUnitTests, PublishHostV6Only) {
  // Start.
  SetHasInterfaces(true);
  Start(false);

  HostPublisher host_publisher;

  EXPECT_TRUE(under_test().PublishHost(kProxyHostName, kAddresses, Media::kBoth, IpVersions::kV6,
                                       false, &host_publisher));
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  // Expect no response to an IPv4 query.
  ReplyAddress sender_address0({192, 168, 78, 9, inet::IpPort::From_uint16_t(5353)},
                               {192, 168, 1, 1}, 1, Media::kBoth, IpVersions::kV4);
  ReceiveQuery(kProxyHostFullName, DnsType::kA, sender_address0);
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  // Expect response to an IPv6 query.
  ReplyAddress sender_address1({0xfe80, 9, inet::IpPort::From_uint16_t(5353)}, {0xfe80, 1}, 1,
                               Media::kBoth, IpVersions::kV6);
  ReceiveQuery(kProxyHostFullName, DnsType::kAaaa, sender_address1);
  RunLoopUntilIdle();

  auto message = ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kBoth, IpVersions::kV6));
  ExpectAddresses(message, MdnsResourceSection::kAnswer, kProxyHostFullName, kAddresses);

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that an 'alternate' publisher publishes from the alternate host name.
TEST_F(MdnsUnitTests, PublishAlt) {
  // Start.
  SetHasInterfaces(true);
  Start(false, {kServiceName});

  Publisher publisher;

  // Publish alt service.
  EXPECT_TRUE(under_test().PublishServiceInstance(kServiceName, kInstanceName, Media::kBoth,
                                                  IpVersions::kBoth, false, &publisher));
  RunLoopUntilIdle();
  auto message = ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kBoth, IpVersions::kBoth));
  ExpectAddresses(message, MdnsResourceSection::kAdditional, kAltHostFullName, {inet::IpAddress()});

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that the alternate host name has a responder when alt services are specified.
TEST_F(MdnsUnitTests, RespondAlt) {
  // Start.
  SetHasInterfaces(true);
  Start(false, {kServiceName});

  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  ReceiveQuery(kAltHostFullName, DnsType::kA, kReplyAddress);
  RunLoopUntilIdle();
  auto message = ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kBoth, IpVersions::kBoth));
  ExpectAddresses(message, MdnsResourceSection::kAnswer, kAltHostFullName, {inet::IpAddress()});

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that |ProxyHostPublisher.PublishProxyHost| can be called more than once for a given
// service instance. This is a regression test for https://fxbug.dev/42075480.
TEST_F(MdnsUnitTests, PublishProxyHostAlreadyPublishedLocally) {
  // Start.
  SetHasInterfaces(true);
  Start(false, {kServiceName});

  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  // Create a |ProxyHostPublisherServiceImpl| attached to the |Mdns| instance under test.
  fuchsia::net::mdns::ProxyHostPublisherPtr service_ptr;
  ProxyHostPublisherServiceImpl service_impl(under_test(), service_ptr.NewRequest(), []() {});
  RunLoopUntilIdle();

  // Publish a proxy host.
  fuchsia::net::mdns::ServiceInstancePublisherPtr publisher1_ptr;
  bool callback1_called = false;
  service_impl.PublishProxyHost(
      kProxyHostName.to_string(), fidl::To<std::vector<fuchsia::net::IpAddress>>(kAddresses), {},
      publisher1_ptr.NewRequest(),
      [&callback1_called](fuchsia::net::mdns::ProxyHostPublisher_PublishProxyHost_Result result) {
        EXPECT_TRUE(result.is_response());
        callback1_called = true;
      });
  RunLoopUntilIdle();
  // We don't expect the callback, because the probe has not completed.
  EXPECT_FALSE(callback1_called);

  // Publish a proxy host of the same name. This call caused a crash before
  // https://fxbug.dev/42075480 was fixed.
  fuchsia::net::mdns::ServiceInstancePublisherPtr publisher2_ptr;
  bool callback2_called = false;
  service_impl.PublishProxyHost(
      kProxyHostName.to_string(), fidl::To<std::vector<fuchsia::net::IpAddress>>(kAddresses), {},
      publisher2_ptr.NewRequest(),
      [&callback2_called](fuchsia::net::mdns::ProxyHostPublisher_PublishProxyHost_Result result) {
        EXPECT_TRUE(result.is_err());
        EXPECT_EQ(fuchsia::net::mdns::PublishProxyHostError::ALREADY_PUBLISHED_LOCALLY,
                  result.err());
        callback2_called = true;
      });
  RunLoopUntilIdle();
  EXPECT_TRUE(callback2_called);

  // Clean up.
  RunLoopUntil([&callback1_called]() { return callback1_called; });

  publisher1_ptr = nullptr;
  RunLoopUntilIdle();

  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that |ProxyHostPublisher.PublishProxyHost| rejects disallowed IP address scopes by closing
// the channel with |ZX_ERR_INVALID_ARGS| without registering or probing the host.
TEST_F(MdnsUnitTests, PublishProxyHostRejectsInvalidAddresses) {
  SetHasInterfaces(true);
  Start(false);
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  EXPECT_FALSE(MdnsAddresses::IsValidProxyHostAddress(inet::IpAddress::kInvalid));

  const std::vector<inet::IpAddress> kValidAddresses{
      inet::IpAddress(10, 0, 0, 1),
      inet::IpAddress(172, 16, 0, 1),
      inet::IpAddress(192, 168, 1, 200),
      inet::IpAddress(1, 2, 3, 4),
      inet::IpAddress(223, 255, 255, 254),
      inet::IpAddress(0xfc00, 1),
      inet::IpAddress(0xfd00, 1),
      inet::IpAddress(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1),
      inet::IpAddress(0x2600, 1),
      inet::IpAddress(0x910b, 0x1234, 0, 0, 0, 0, 0, 1),
      inet::IpAddress(0x0100, 0, 0, 1, 0, 0, 0, 1),
      inet::IpAddress(0, 0, 0, 0, 0, 1, 0, 1),
  };
  for (const auto& address : kValidAddresses) {
    EXPECT_TRUE(MdnsAddresses::IsValidProxyHostAddress(address)) << address;
  }

  const std::vector<inet::IpAddress> kInvalidAddresses{
      // IPv4 unspecified / "this network" (0.0.0.0/8).
      inet::IpAddress(0, 0, 0, 0),
      inet::IpAddress(0, 1, 2, 3),
      // IPv4 loopback (127.0.0.0/8).
      inet::IpAddress(127, 0, 0, 1),
      inet::IpAddress(127, 0, 0, 2),
      inet::IpAddress(127, 255, 255, 255),
      // IPv4 link-local (169.254.0.0/16).
      inet::IpAddress(169, 254, 0, 1),
      inet::IpAddress(169, 254, 169, 254),
      // IPv4 multicast (224.0.0.0/4).
      inet::IpAddress(224, 0, 0, 1),
      inet::IpAddress(224, 0, 0, 251),
      inet::IpAddress(239, 255, 255, 255),
      // IPv4 reserved (240.0.0.0/4) and limited broadcast (255.255.255.255).
      inet::IpAddress(240, 0, 0, 1),
      inet::IpAddress(255, 255, 255, 255),
      // IPv6 unspecified and loopback.
      inet::IpAddress(0, 0, 0, 0, 0, 0, 0, 0),
      inet::IpAddress(0, 0, 0, 0, 0, 0, 0, 1),
      // IPv6 link-local (fe80::/10) and deprecated site-local (fec0::/10).
      inet::IpAddress(0xfe80, 1),
      inet::IpAddress(0xfebf, 1),
      inet::IpAddress(0xfec0, 1),
      inet::IpAddress(0xfeff, 1),
      // IPv6 multicast (ff00::/8).
      inet::IpAddress(0xff02, 0xfb),
      inet::IpAddress(0xff0e, 1),
      // IPv4-mapped (::ffff:0:0/96), IPv4-compatible (::/96), and IPv4-translated
      // (::ffff:0:0:0/96).
      inet::IpAddress(127, 0, 0, 1).mapped_as_v6(),
      inet::IpAddress(192, 168, 1, 1).mapped_as_v6(),
      inet::IpAddress(0, 0, 0, 0, 0, 0, 0x7f00, 1),
      inet::IpAddress(0, 0, 0, 0, 0xffff, 0, 0x7f00, 1),
      // IPv6 discard-only (100::/64).
      inet::IpAddress(0x0100, 1),
  };

  auto expect_rejected = [this](const std::vector<inet::IpAddress>& addresses) {
    fuchsia::net::mdns::ProxyHostPublisherPtr service_ptr;
    bool deleter_called = false;
    std::optional<zx_status_t> error_status;
    service_ptr.set_error_handler([&error_status](zx_status_t status) { error_status = status; });
    ProxyHostPublisherServiceImpl service_impl(under_test(), service_ptr.NewRequest(),
                                               [&deleter_called] { deleter_called = true; });

    fuchsia::net::mdns::ProxyHostPublicationOptions options;
    options.set_perform_probe(false);
    fuchsia::net::mdns::ServiceInstancePublisherPtr publisher_ptr;
    bool callback_called = false;
    service_ptr->PublishProxyHost(
        kProxyHostName.to_string(), fidl::To<std::vector<fuchsia::net::IpAddress>>(addresses),
        std::move(options), publisher_ptr.NewRequest(),
        [&callback_called](fuchsia::net::mdns::ProxyHostPublisher_PublishProxyHost_Result) {
          callback_called = true;
        });
    RunLoopUntilIdle();

    EXPECT_TRUE(deleter_called);
    ASSERT_TRUE(error_status.has_value());
    EXPECT_EQ(ZX_ERR_INVALID_ARGS, *error_status);
    EXPECT_FALSE(callback_called);
    ExpectSendMessageNotCalled();
  };

  for (const auto& address : kInvalidAddresses) {
    SCOPED_TRACE(address.ToString());
    EXPECT_FALSE(MdnsAddresses::IsValidProxyHostAddress(address));
    expect_rejected({address});
  }

  // A request mixing a valid and a disallowed address must be rejected as a whole.
  {
    SCOPED_TRACE("mixed valid and loopback");
    expect_rejected({inet::IpAddress(192, 168, 1, 200), inet::IpAddress(127, 0, 0, 1)});
  }

  // An in-process call with an invalid FIDL union tag must also be rejected cleanly.
  {
    fuchsia::net::mdns::ProxyHostPublisherPtr service_ptr;
    bool deleter_called = false;
    std::optional<zx_status_t> error_status;
    service_ptr.set_error_handler([&error_status](zx_status_t status) { error_status = status; });
    ProxyHostPublisherServiceImpl service_impl(under_test(), service_ptr.NewRequest(),
                                               [&deleter_called] { deleter_called = true; });

    std::vector<fuchsia::net::IpAddress> invalid_tag_addresses(1);
    fuchsia::net::mdns::ServiceInstancePublisherPtr publisher_ptr;
    bool callback_called = false;
    service_impl.PublishProxyHost(
        kProxyHostName.to_string(), std::move(invalid_tag_addresses), {},
        publisher_ptr.NewRequest(),
        [&callback_called](fuchsia::net::mdns::ProxyHostPublisher_PublishProxyHost_Result) {
          callback_called = true;
        });
    RunLoopUntilIdle();

    EXPECT_TRUE(deleter_called);
    ASSERT_TRUE(error_status.has_value());
    EXPECT_EQ(ZX_ERR_INVALID_ARGS, *error_status);
    EXPECT_FALSE(callback_called);
    ExpectSendMessageNotCalled();
  }

  // None of the rejected calls reserved the host name; publishing valid ULA/GUA addresses succeeds.
  const std::vector<inet::IpAddress> kProxyAddresses{
      inet::IpAddress(0xfd00, 1),
      inet::IpAddress(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1),
  };
  fuchsia::net::mdns::ProxyHostPublisherPtr service_ptr;
  ProxyHostPublisherServiceImpl service_impl(under_test(), service_ptr.NewRequest(), [] {});
  fuchsia::net::mdns::ServiceInstancePublisherPtr publisher_ptr;
  std::optional<fuchsia::net::mdns::ProxyHostPublisher_PublishProxyHost_Result> publish_result;
  service_ptr->PublishProxyHost(
      kProxyHostName.to_string(), fidl::To<std::vector<fuchsia::net::IpAddress>>(kProxyAddresses),
      {}, publisher_ptr.NewRequest(),
      [&publish_result](fuchsia::net::mdns::ProxyHostPublisher_PublishProxyHost_Result result) {
        publish_result = std::move(result);
      });
  RunLoopUntil([&publish_result] { return publish_result.has_value(); });
  ASSERT_TRUE(publish_result.has_value());
  ASSERT_TRUE(publish_result->is_response());

  // Once probing succeeds, a new resolver receives the published proxy host addresses.
  fuchsia::net::mdns::HostNameResolverPtr resolver_ptr;
  HostNameResolverServiceImpl resolver_impl(under_test(), resolver_ptr.NewRequest(), [] {});
  std::optional<std::vector<fuchsia::net::mdns::HostAddress>> resolve_result;
  resolver_ptr->ResolveHostName(
      kProxyHostName.to_string(), zx::sec(5).get(), {},
      [&resolve_result](std::vector<fuchsia::net::mdns::HostAddress> addresses) {
        resolve_result = std::move(addresses);
      });
  RunLoopUntilIdle();
  ASSERT_TRUE(resolve_result.has_value());
  EXPECT_EQ(kProxyAddresses.size(), resolve_result->size());
  for (const auto& expected : kProxyAddresses) {
    EXPECT_NE(
        std::ranges::find_if(*resolve_result,
                             [&expected](const fuchsia::net::mdns::HostAddress& host_address) {
                               return host_address.interface == 0u &&
                                      inet::IpAddress(host_address.address) == expected;
                             }),
        resolve_result->end())
        << expected;
  }

  publisher_ptr = nullptr;
  RunLoopUntilIdle();

  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that |ProxyHostPublisher.PublishProxyHost| ignores |perform_probe=false|, does not replay
// an unprobed proxy host to newly added resolvers, rejects a conflicting host name on the subnet,
// and does not clear an existing subscriber's wire-derived addresses when the probe fails.
TEST_F(MdnsUnitTests, PublishProxyHostAlwaysProbesAndDoesNotReplayWhileProbing) {
  SetHasInterfaces(true);
  Start(false);
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  class TestHostNameSubscriber : public Mdns::HostNameSubscriber {
   public:
    void AddressesChanged(std::vector<HostAddress> addresses) override {
      ++call_count_;
      addresses_ = std::move(addresses);
    }

    size_t call_count() const { return call_count_; }
    const std::vector<HostAddress>& addresses() const { return addresses_; }

   private:
    size_t call_count_ = 0;
    std::vector<HostAddress> addresses_;
  };

  const inet::IpAddress kWireAddress(192, 168, 1, 55);
  const inet::IpAddress kSpoofedAddress(192, 168, 1, 200);

  auto send_wire_response = [this, &kWireAddress] {
    auto response = std::make_unique<DnsMessage>();
    response->header_.SetResponse(true);
    response->header_.SetAuthoritativeAnswer(true);
    auto resource = MakeAddressResource(kProxyHostFullName, kWireAddress);
    resource->time_to_live_ = DnsResource::kShortTimeToLive;
    response->answers_.push_back(std::move(resource));
    response->UpdateCounts();
    ReceiveMessage(std::move(response), kReplyAddress);
  };

  // Seed an active subscriber with the genuine wire-derived address.
  TestHostNameSubscriber subscriber;
  under_test().SubscribeToHostName(kProxyHostName, Media::kBoth, IpVersions::kBoth,
                                   /*include_local=*/true, /*include_local_proxies=*/true,
                                   &subscriber);
  RunLoopUntilIdle();
  get_and_clear_send_message_called();

  send_wire_response();
  RunLoopUntilIdle();
  ASSERT_EQ(1u, subscriber.call_count());
  ASSERT_EQ(1u, subscriber.addresses().size());
  EXPECT_EQ(kWireAddress, subscriber.addresses()[0].address());
  get_and_clear_send_message_called();

  // Attempt to publish a proxy host for the same name with |perform_probe=false|.
  fuchsia::net::mdns::ProxyHostPublisherPtr service_ptr;
  ProxyHostPublisherServiceImpl service_impl(under_test(), service_ptr.NewRequest(), [] {});
  fuchsia::net::mdns::ProxyHostPublicationOptions options;
  options.set_perform_probe(false);
  fuchsia::net::mdns::ServiceInstancePublisherPtr publisher_ptr;
  std::optional<fuchsia::net::mdns::ProxyHostPublisher_PublishProxyHost_Result> publish_result;
  service_ptr->PublishProxyHost(
      kProxyHostName.to_string(),
      fidl::To<std::vector<fuchsia::net::IpAddress>>(std::vector<inet::IpAddress>{kSpoofedAddress}),
      std::move(options), publisher_ptr.NewRequest(),
      [&publish_result](fuchsia::net::mdns::ProxyHostPublisher_PublishProxyHost_Result result) {
        publish_result = std::move(result);
      });
  RunLoopUntilIdle();
  EXPECT_FALSE(publish_result.has_value());

  // Wait for the first probe message and verify it probes with an ANY question.
  RunLoopUntil([this] { return send_message_called(); });
  DnsMessage probe =
      ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kBoth, IpVersions::kBoth));
  EXPECT_FALSE(probe.header_.response());
  ASSERT_EQ(1u, probe.questions_.size());
  EXPECT_EQ(kProxyHostFullName, probe.questions_[0]->name_);
  EXPECT_EQ(DnsType::kAny, probe.questions_[0]->type_);
  EXPECT_TRUE(probe.questions_[0]->unicast_response_);
  EXPECT_TRUE(probe.answers_.empty());
  EXPECT_TRUE(probe.additionals_.empty());
  ExpectAddresses(probe, MdnsResourceSection::kAuthority, kProxyHostFullName, {kSpoofedAddress});
  EXPECT_FALSE(publish_result.has_value());

  // Start a resolver while the probe is still in progress; it must not receive the unprobed proxy.
  fuchsia::net::mdns::HostNameResolverPtr resolver_ptr;
  HostNameResolverServiceImpl resolver_impl(under_test(), resolver_ptr.NewRequest(), [] {});
  std::optional<std::vector<fuchsia::net::mdns::HostAddress>> resolve_result;
  resolver_ptr->ResolveHostName(
      kProxyHostName.to_string(), zx::sec(5).get(), {},
      [&resolve_result](std::vector<fuchsia::net::mdns::HostAddress> addresses) {
        resolve_result = std::move(addresses);
      });
  RunLoopUntilIdle();
  EXPECT_FALSE(resolve_result.has_value());
  EXPECT_FALSE(publish_result.has_value());

  // Simulate the genuine host replying on the subnet.
  send_wire_response();
  RunLoopUntil([&publish_result, &resolve_result] {
    return publish_result.has_value() && resolve_result.has_value();
  });
  RunLoopUntilIdle();

  ASSERT_TRUE(publish_result.has_value());
  ASSERT_TRUE(publish_result->is_err());
  EXPECT_EQ(fuchsia::net::mdns::PublishProxyHostError::ALREADY_PUBLISHED_ON_SUBNET,
            publish_result->err());

  ASSERT_TRUE(resolve_result.has_value());
  ASSERT_EQ(1u, resolve_result->size());
  EXPECT_EQ(kWireAddress, inet::IpAddress((*resolve_result)[0].address));
  EXPECT_EQ(kReplyAddress.interface_id(), (*resolve_result)[0].interface);

  // The failed probe must not have modified or cleared the subscriber's wire-derived address.
  EXPECT_EQ(1u, subscriber.call_count());
  ASSERT_EQ(1u, subscriber.addresses().size());
  EXPECT_EQ(kWireAddress, subscriber.addresses()[0].address());

  // The rejected proxy host must not answer subsequent queries.
  get_and_clear_send_message_called();
  ReceiveQuery(kProxyHostFullName, DnsType::kA, kReplyAddress);
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  subscriber.Unsubscribe();
  RunLoopUntilIdle();

  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that |ProxyHostPublisher.PublishProxyHost| still accepts an empty address list when
// probing is enforced, and that publishing a service instance on the resulting proxy host neither
// crashes nor advertises/reports local host addresses.
TEST_F(MdnsUnitTests, PublishProxyHostEmptyAddressesProbesAndSucceeds) {
  SetHasInterfaces(true);
  SetLocalHostAddresses(
      {HostAddress(inet::IpAddress(192, 168, 1, 10), 1, zx::sec(DnsResource::kShortTimeToLive))});
  Start(false);
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  fuchsia::net::mdns::ProxyHostPublisherPtr service_ptr;
  ProxyHostPublisherServiceImpl service_impl(under_test(), service_ptr.NewRequest(), [] {});
  fuchsia::net::mdns::ProxyHostPublicationOptions options;
  options.set_perform_probe(false);
  fuchsia::net::mdns::ServiceInstancePublisherPtr publisher_ptr;
  std::optional<fuchsia::net::mdns::ProxyHostPublisher_PublishProxyHost_Result> publish_result;
  service_ptr->PublishProxyHost(
      kProxyHostName.to_string(), {}, std::move(options), publisher_ptr.NewRequest(),
      [&publish_result](fuchsia::net::mdns::ProxyHostPublisher_PublishProxyHost_Result result) {
        publish_result = std::move(result);
      });
  RunLoopUntilIdle();
  EXPECT_FALSE(publish_result.has_value());

  RunLoopUntil([this] { return send_message_called(); });
  DnsMessage probe =
      ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kBoth, IpVersions::kBoth));
  EXPECT_FALSE(probe.header_.response());
  ASSERT_EQ(1u, probe.questions_.size());
  EXPECT_EQ(kProxyHostFullName, probe.questions_[0]->name_);
  EXPECT_EQ(DnsType::kAny, probe.questions_[0]->type_);
  EXPECT_TRUE(probe.authorities_.empty());

  RunLoopUntil([&publish_result] { return publish_result.has_value(); });
  ASSERT_TRUE(publish_result.has_value());
  ASSERT_TRUE(publish_result->is_response());

  class TestPublicationResponder : public fuchsia::net::mdns::ServiceInstancePublicationResponder {
   public:
    void OnPublication(fuchsia::net::mdns::ServiceInstancePublicationCause publication_cause,
                       fidl::StringPtr subtype,
                       std::vector<fuchsia::net::IpAddress> source_addresses,
                       OnPublicationCallback callback) override {
      pending_callback_ = std::move(callback);
    }

    bool has_pending_callback() const { return static_cast<bool>(pending_callback_); }

    void ReplyWithPort(uint16_t port) {
      fuchsia::net::mdns::ServiceInstancePublication publication;
      publication.set_port(port);
      auto callback = std::move(pending_callback_);
      callback(fpromise::ok(std::move(publication)));
    }

   private:
    OnPublicationCallback pending_callback_;
  };

  TestPublicationResponder responder;
  fuchsia::net::mdns::ServiceInstancePublicationResponderHandle responder_handle;
  fidl::Binding<fuchsia::net::mdns::ServiceInstancePublicationResponder> responder_binding(
      &responder, responder_handle.NewRequest());

  std::optional<fuchsia::net::mdns::ServiceInstancePublisher_PublishServiceInstance_Result>
      instance_publish_result;
  publisher_ptr->PublishServiceInstance(
      kServiceName.to_string(), kInstanceName, {}, std::move(responder_handle),
      [&instance_publish_result](
          fuchsia::net::mdns::ServiceInstancePublisher_PublishServiceInstance_Result result) {
        instance_publish_result = std::move(result);
      });

  RunLoopUntil([&instance_publish_result, &responder] {
    return instance_publish_result.has_value() && responder.has_pending_callback();
  });
  ASSERT_TRUE(instance_publish_result.has_value());
  ASSERT_TRUE(instance_publish_result->is_response());

  // Clear probe traffic before replying so the captured message is the initial announcement.
  get_and_clear_send_message_called();
  responder.ReplyWithPort(kPort.as_uint16_t());
  RunLoopUntil([this] { return send_message_called(); });

  DnsMessage announcement =
      ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kBoth, IpVersions::kBoth));
  auto ptr =
      ExpectResource(announcement, MdnsResourceSection::kAnswer, kServiceFullName, DnsType::kPtr);
  ASSERT_NE(nullptr, ptr);
  EXPECT_EQ(kInstanceFullName, ptr->ptr_.pointer_domain_name_);
  auto srv = ExpectResource(announcement, MdnsResourceSection::kAdditional, kInstanceFullName,
                            DnsType::kSrv);
  ASSERT_NE(nullptr, srv);
  EXPECT_EQ(kPort, srv->srv_.port_);
  EXPECT_EQ(kProxyHostFullName, srv->srv_.target_);
  auto txt = ExpectResource(announcement, MdnsResourceSection::kAdditional, kInstanceFullName,
                            DnsType::kTxt);
  ASSERT_NE(nullptr, txt);
  EXPECT_TRUE(txt->txt_.strings_.empty());
  ExpectNoOtherQuestionOrResource(announcement);

  // Local replay must treat the instance as coming from a proxy and must not include local host
  // addresses.
  auto excluded_resolved = std::make_shared<bool>(false);
  under_test().ResolveServiceInstance(
      kServiceName, kInstanceName, zx::clock::get_monotonic() + zx::sec(5), Media::kBoth,
      IpVersions::kBoth, /*include_local=*/true, /*include_local_proxies=*/false,
      [excluded_resolved](fuchsia::net::mdns::ServiceInstance) { *excluded_resolved = true; });
  RunLoopUntilIdle();
  EXPECT_FALSE(*excluded_resolved);

  std::optional<fuchsia::net::mdns::ServiceInstance> proxy_resolved;
  under_test().ResolveServiceInstance(
      kServiceName, kInstanceName, zx::clock::get_monotonic() + zx::sec(5), Media::kBoth,
      IpVersions::kBoth, /*include_local=*/false, /*include_local_proxies=*/true,
      [&proxy_resolved](fuchsia::net::mdns::ServiceInstance instance) {
        proxy_resolved = std::move(instance);
      });
  RunLoopUntilIdle();
  ASSERT_TRUE(proxy_resolved.has_value());
  ASSERT_TRUE(proxy_resolved->has_target());
  EXPECT_EQ(kProxyHostName.to_string(), proxy_resolved->target());
  EXPECT_FALSE(proxy_resolved->has_ipv4_endpoint());
  EXPECT_FALSE(proxy_resolved->has_ipv6_endpoint());
  ASSERT_TRUE(proxy_resolved->has_addresses());
  EXPECT_TRUE(proxy_resolved->addresses().empty());

  responder_binding.Close(ZX_ERR_PEER_CLOSED);
  publisher_ptr = nullptr;
  RunLoopUntilIdle();

  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that |DeferMessages| and |UndeferMessages| work.
TEST_F(MdnsUnitTests, DeferAndUndeferMessages) {
  // Start.
  SetHasInterfaces(true);
  Start(false, {kServiceName});

  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  auto& agent_owner = static_cast<MdnsAgent::Owner&>(under_test());

  agent_owner.SendAddresses(MdnsResourceSection::kAnswer,
                            ReplyAddress::Multicast(Media::kBoth, IpVersions::kBoth));

  // Maybe send messages with one deferral. This should not produce any messages.
  auto seq = agent_owner.DeferMessages();
  agent_owner.MaybeSendMessages();
  ExpectSendMessageNotCalled();

  // Maybe send messages with two deferral. This should not produce any messages.
  EXPECT_EQ(seq, agent_owner.DeferMessages());
  agent_owner.MaybeSendMessages();
  ExpectSendMessageNotCalled();

  // Maybe send messages with one deferral. This should not produce any messages.
  agent_owner.UndeferMessages(seq);
  agent_owner.MaybeSendMessages();
  ExpectSendMessageNotCalled();

  // Maybe send messages with no deferrals. This should produce a messages.
  agent_owner.UndeferMessages(seq);
  agent_owner.MaybeSendMessages();
  ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kBoth, IpVersions::kBoth));

  // Clean up.
  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that |HostNameResolver.ResolveHostName| rejects a host name with a label exceeding 63
// bytes (e.g., 192 bytes, which would otherwise be encoded as a 0xC0 compression pointer).
TEST_F(MdnsUnitTests, ResolveHostNameInvalidHostName) {
  SetHasInterfaces(true);
  Start(false);

  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  fuchsia::net::mdns::HostNameResolverPtr service_ptr;
  bool deleter_called = false;
  HostNameResolverServiceImpl service_impl(under_test(), service_ptr.NewRequest(),
                                           [&deleter_called]() { deleter_called = true; });
  RunLoopUntilIdle();

  bool callback_called = false;
  service_ptr->ResolveHostName(
      std::string(192, 'a'), zx::sec(1).get(), {},
      [&callback_called](std::vector<fuchsia::net::mdns::HostAddress> addresses) {
        callback_called = true;
      });
  RunLoopUntilIdle();

  EXPECT_TRUE(deleter_called);
  EXPECT_FALSE(callback_called);
  ExpectSendMessageNotCalled();

  under_test().Stop();
  RunLoopUntilIdle();
}

// Creates an |InterfaceHandle<T>| whose channel lacks |ZX_RIGHT_WRITE| so the first outgoing proxy
// message fails synchronously with |ZX_ERR_ACCESS_DENIED| inside |ProxyController::Send| and
// invokes the proxy error handler synchronously (even when sent across a real FIDL channel).
template <typename T>
fidl::InterfaceHandle<T> MakeUnwritableHandle(zx::channel* peer_out) {
  zx::channel client_end;
  zx::channel server_end;
  FX_CHECK(zx::channel::create(0, &client_end, &server_end) == ZX_OK);
  zx::channel unwritable_client_end;
  FX_CHECK(client_end.replace(ZX_RIGHT_READ | ZX_RIGHT_WAIT | ZX_RIGHT_TRANSFER,
                              &unwritable_client_end) == ZX_OK);
  *peer_out = std::move(server_end);
  return fidl::InterfaceHandle<T>(std::move(unwritable_client_end));
}

// Subscribing via the deprecated |Subscriber| protocol with a client handle that
// synchronously fails outgoing writes must cleanly delete and unsubscribe the
// subscriber during |ReportAllDiscoveries| (and initial |SendQuery|) without
// dereferencing an unbound proxy.
TEST_F(MdnsUnitTests, DeprecatedSubscribeToServiceSynchronousError) {
  SetHasInterfaces(true);
  Start(false);
  RunLoopUntilIdle();

  sys::ComponentContext context(sys::ServiceDirectory::CreateFromNamespace());
  MdnsDeprecatedServiceImpl service_impl(under_test(), &context);
  service_impl.OnReady();

  // Establish an active |InstanceRequestor| with two discovered instances so |ReportAllDiscoveries|
  // has multiple entries to iterate over.
  fuchsia::net::mdns::ServiceSubscriberHandle open_handle;
  auto open_request = open_handle.NewRequest();
  service_impl.SubscribeToService(kServiceName.to_string(), std::move(open_handle));
  RunLoopUntilIdle();

  ReceivePtrQueryResponseForInstance(DnsName("my1._yardapult._tcp.local."));
  ReceivePtrQueryResponseForInstance(DnsName("my2._yardapult._tcp.local."));
  RunLoopUntilIdle();

  // Subscribe with an unwritable handle while >= 2 instances are cached so |OnInstanceDiscovered|
  // synchronously triggers |MaybeDelete| on the first iteration of |ReportAllDiscoveries|.
  zx::channel peer1;
  service_impl.SubscribeToService(
      kServiceName.to_string(),
      MakeUnwritableHandle<fuchsia::net::mdns::ServiceSubscriber>(&peer1));
  RunLoopUntilIdle();

  // Also subscribe when no |InstanceRequestor| exists yet so |SendQuery| -> |OnQuery| synchronously
  // triggers |MaybeDelete| during |AddAgent|, then inject a response to ensure the deleted
  // subscriber is no longer registered.
  zx::channel peer2;
  service_impl.SubscribeToService(
      "_other._tcp.", MakeUnwritableHandle<fuchsia::net::mdns::ServiceSubscriber>(&peer2));
  RunLoopUntilIdle();

  under_test().Stop();
  RunLoopUntilIdle();
}

// Tests that publishing via the deprecated |Publisher| protocol with an unwritable responder
// handle cleanly unpublishes and destroys the publisher without crashing or leaking registration.
TEST_F(MdnsUnitTests, DeprecatedPublishServiceInstanceSynchronousError) {
  SetHasInterfaces(true);
  Start(false);
  RunLoopUntilIdle();

  sys::ComponentContext context(sys::ServiceDirectory::CreateFromNamespace());
  MdnsDeprecatedServiceImpl service_impl(under_test(), &context);
  service_impl.OnReady();

  zx::channel peer;
  bool callback_called = false;
  service_impl.PublishServiceInstance(
      kServiceName.to_string(), kInstanceName,
      fuchsia::net::mdns::Media::WIRED | fuchsia::net::mdns::Media::WIRELESS,
      /*perform_probe=*/false,
      MakeUnwritableHandle<fuchsia::net::mdns::PublicationResponder>(&peer),
      [&callback_called](fuchsia::net::mdns::Publisher_PublishServiceInstance_Result result) {
        EXPECT_TRUE(result.is_response());
        callback_called = true;
      });
  // Probing is enforced even when |perform_probe| is false, so wait for the probe to complete and
  // trigger the initial |OnPublication| call.
  RunLoopUntilIdle();
  EXPECT_FALSE(callback_called);
  RunLoopUntil([&callback_called] { return callback_called; });
  RunLoopUntilIdle();
  EXPECT_TRUE(callback_called);

  // Inbound queries must not hit a dangling responder, and re-publishing the same instance must
  // succeed immediately because the failed responder unpublished itself synchronously.
  ReceiveQuery(kServiceFullName, DnsType::kPtr, kReplyAddress);
  RunLoopUntilIdle();

  Publisher publisher;
  EXPECT_TRUE(under_test().PublishServiceInstance(kServiceName, kInstanceName, Media::kBoth,
                                                  IpVersions::kBoth, false, &publisher));

  under_test().Stop();
  RunLoopUntilIdle();
}

namespace {

class TestDeprecatedPublicationResponder : public fuchsia::net::mdns::PublicationResponder {
 public:
  void OnPublication(fuchsia::net::mdns::PublicationCause publication_cause,
                     fidl::StringPtr subtype, std::vector<fuchsia::net::IpAddress> source_addresses,
                     OnPublicationCallback callback) override {
    ++on_publication_count_;
    auto publication = std::make_unique<fuchsia::net::mdns::Publication>();
    publication->port = 1234;
    callback(std::move(publication));
  }

  size_t on_publication_count() const { return on_publication_count_; }

 private:
  size_t on_publication_count_ = 0;
};

}  // namespace

// Tests that the deprecated |Publisher| protocol ignores |perform_probe=false| and rejects a
// conflicting instance on the subnet without emitting announcement or goodbye records.
TEST_F(MdnsUnitTests, DeprecatedPublishServiceInstanceAlwaysProbes) {
  SetHasInterfaces(true);
  Start(false);
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  sys::ComponentContext context(sys::ServiceDirectory::CreateFromNamespace());
  MdnsDeprecatedServiceImpl service_impl(under_test(), &context);
  service_impl.OnReady();

  TestDeprecatedPublicationResponder responder;
  fuchsia::net::mdns::PublicationResponderHandle responder_handle;
  fidl::Binding<fuchsia::net::mdns::PublicationResponder> responder_binding(
      &responder, responder_handle.NewRequest());

  std::optional<fuchsia::net::mdns::Publisher_PublishServiceInstance_Result> publish_result;
  service_impl.PublishServiceInstance(
      kServiceName.to_string(), kInstanceName,
      fuchsia::net::mdns::Media::WIRED | fuchsia::net::mdns::Media::WIRELESS,
      /*perform_probe=*/false, std::move(responder_handle),
      [&publish_result](fuchsia::net::mdns::Publisher_PublishServiceInstance_Result result) {
        publish_result = std::move(result);
      });

  responder_binding.events().Reannounce();

  RunLoopUntilIdle();
  EXPECT_FALSE(publish_result.has_value());
  EXPECT_EQ(0u, responder.on_publication_count());

  RunLoopUntil([this] { return send_message_called(); });
  DnsMessage probe =
      ExpectSendMessageCalled(ReplyAddress::Multicast(Media::kBoth, IpVersions::kBoth));
  EXPECT_FALSE(probe.header_.response());
  ASSERT_EQ(1u, probe.questions_.size());
  EXPECT_EQ(kInstanceFullName, probe.questions_[0]->name_);
  EXPECT_EQ(DnsType::kAny, probe.questions_[0]->type_);
  EXPECT_TRUE(probe.questions_[0]->unicast_response_);
  EXPECT_TRUE(probe.answers_.empty());
  EXPECT_TRUE(probe.additionals_.empty());
  ASSERT_EQ(1u, probe.authorities_.size());
  EXPECT_EQ(kInstanceFullName, probe.authorities_[0]->name_);
  EXPECT_EQ(DnsType::kSrv, probe.authorities_[0]->type_);
  EXPECT_EQ(kLocalHostFullName, probe.authorities_[0]->srv_.target_);
  EXPECT_FALSE(publish_result.has_value());
  EXPECT_EQ(0u, responder.on_publication_count());

  // Simulate a conflicting SRV record from another host on the subnet.
  auto conflict = std::make_unique<DnsMessage>();
  conflict->header_.SetResponse(true);
  conflict->header_.SetAuthoritativeAnswer(true);
  auto srv = std::make_shared<DnsResource>(kInstanceFullName, DnsType::kSrv);
  srv->srv_.port_ = inet::IpPort::From_uint16_t(4321);
  srv->srv_.target_ = DnsName("other-host.local.");
  conflict->answers_.push_back(std::move(srv));
  conflict->UpdateCounts();
  ReceiveMessage(std::move(conflict), kReplyAddress);

  RunLoopUntil([&publish_result] { return publish_result.has_value(); });
  RunLoopUntilIdle();

  ASSERT_TRUE(publish_result.has_value());
  ASSERT_TRUE(publish_result->is_err());
  EXPECT_EQ(fuchsia::net::mdns::Error::ALREADY_PUBLISHED_ON_SUBNET, publish_result->err());
  EXPECT_EQ(0u, responder.on_publication_count());
  ExpectSendMessageNotCalled();

  responder_binding.Close(ZX_ERR_PEER_CLOSED);
  RunLoopUntilIdle();
  ExpectSendMessageNotCalled();

  under_test().Stop();
  RunLoopUntilIdle();
}

}  // namespace mdns::test
