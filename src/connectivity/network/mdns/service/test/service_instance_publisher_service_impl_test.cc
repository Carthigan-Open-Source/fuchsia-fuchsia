// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/network/mdns/service/services/service_instance_publisher_service_impl.h"

#include <fuchsia/net/mdns/cpp/fidl.h>

#include <optional>
#include <vector>

#include "src/connectivity/network/mdns/service/encoding/dns_formatting.h"
#include "src/connectivity/network/mdns/service/encoding/dns_message.h"
#include "src/lib/testing/loop_fixture/real_loop_fixture.h"

namespace mdns {
namespace test {

class ServiceInstancePublisherServiceImplTests
    : public gtest::RealLoopFixture,
      public fuchsia::net::mdns::ServiceInstancePublicationResponder {
 public:
  void OnPublication(fuchsia::net::mdns::ServiceInstancePublicationCause publication_cause,
                     fidl::StringPtr subtype, std::vector<fuchsia::net::IpAddress> source_addresses,
                     OnPublicationCallback callback) override {
    on_publication_request_count_++;
    if (on_publication_handler_) {
      on_publication_handler_();
    }
    if (auto_respond_) {
      if (publication_port_.has_value()) {
        fuchsia::net::mdns::ServiceInstancePublication publication;
        publication.set_port(*publication_port_);
        callback(
            fuchsia::net::mdns::ServiceInstancePublicationResponder_OnPublication_Result::
                WithResponse(
                    fuchsia::net::mdns::ServiceInstancePublicationResponder_OnPublication_Response(
                        std::move(publication))));
      } else {
        callback(fpromise::error(fuchsia::net::mdns::OnPublicationError::DO_NOT_RESPOND));
      }
    } else {
      pending_publication_callbacks_.push_back(std::move(callback));
    }
  }

  size_t on_publication_request_count() {
    auto result = on_publication_request_count_;
    on_publication_request_count_ = 0;
    return result;
  }

  void set_on_publication_handler(fit::closure handler) {
    on_publication_handler_ = std::move(handler);
  }

  void set_auto_respond(bool auto_respond) { auto_respond_ = auto_respond; }

  void set_publication_port(std::optional<uint16_t> port) { publication_port_ = port; }

  std::vector<OnPublicationCallback>& pending_publication_callbacks() {
    return pending_publication_callbacks_;
  }

 private:
  size_t on_publication_request_count_ = 0;
  fit::closure on_publication_handler_;
  bool auto_respond_ = true;
  std::optional<uint16_t> publication_port_;
  std::vector<OnPublicationCallback> pending_publication_callbacks_;
};

namespace {

class TestTransceiver : public Mdns::Transceiver {
 public:
  // Mdns::Transceiver implementation.
  void SetVerbose(bool verbose) override {}

  void Start(fuchsia::net::interfaces::WatcherPtr watcher, fit::closure link_change_callback,
             InboundMessageCallback inbound_message_callback,
             InterfaceTransceiverCreateFunction transceiver_factory) override {
    inbound_message_callback_ = std::move(inbound_message_callback);
    link_change_callback();
  }

  void Stop() override {}

  bool HasInterfaces() override { return true; }

  void SendMessages(
      std::unordered_map<ReplyAddress, Mdns::DnsMessageBuilder, Mdns::ReplyAddressHash> messages)
      override {
    for (const auto& [reply_address, builder] : messages) {
      DnsMessage message;
      builder.Build(message);
      sent_messages_.push_back(std::move(message));
    }
  }

  void LogTraffic() override {}

  std::vector<HostAddress> LocalHostAddresses() override { return std::vector<HostAddress>(); }

  const std::vector<DnsMessage>& sent_messages() const { return sent_messages_; }

  void InjectQuestion(const DnsName& name, DnsType type) {
    auto message = std::make_unique<DnsMessage>();
    message->questions_.push_back(std::make_shared<DnsQuestion>(name, type));
    inbound_message_callback_(std::move(message), ReplyAddress());
  }

  void InjectConflictingSrv(const DnsName& instance_full_name, const DnsName& target_full_name,
                            uint16_t port) {
    auto message = std::make_unique<DnsMessage>();
    message->header_.SetResponse(true);
    message->header_.SetAuthoritativeAnswer(true);
    auto srv = std::make_shared<DnsResource>(instance_full_name, DnsType::kSrv);
    srv->srv_.port_ = inet::IpPort::From_uint16_t(port);
    srv->srv_.target_ = target_full_name;
    message->answers_.push_back(std::move(srv));
    message->UpdateCounts();
    ReplyAddress sender(inet::SocketAddress(192, 168, 1, 1, inet::IpPort::From_uint16_t(5353)),
                        inet::IpAddress(192, 168, 1, 100), /*interface_id=*/1, Media::kWired,
                        IpVersions::kV4);
    inbound_message_callback_(std::move(message), sender);
  }

 private:
  InboundMessageCallback inbound_message_callback_;
  std::vector<DnsMessage> sent_messages_;
};

void ExpectProbeMessage(const DnsMessage& message, const DnsName& instance_full_name,
                        const DnsName& host_full_name) {
  EXPECT_FALSE(message.header_.response());
  ASSERT_EQ(1u, message.questions_.size());
  EXPECT_EQ(instance_full_name, message.questions_[0]->name_);
  EXPECT_EQ(DnsType::kAny, message.questions_[0]->type_);
  EXPECT_TRUE(message.questions_[0]->unicast_response_);
  EXPECT_TRUE(message.answers_.empty());
  EXPECT_TRUE(message.additionals_.empty());
  ASSERT_EQ(1u, message.authorities_.size());
  EXPECT_EQ(instance_full_name, message.authorities_[0]->name_);
  EXPECT_EQ(DnsType::kSrv, message.authorities_[0]->type_);
  EXPECT_EQ(host_full_name, message.authorities_[0]->srv_.target_);
}

void ExpectNoResponseMessages(const std::vector<DnsMessage>& messages) {
  for (const auto& message : messages) {
    EXPECT_FALSE(message.header_.response());
    EXPECT_TRUE(message.answers_.empty());
    EXPECT_TRUE(message.additionals_.empty());
  }
}

}  // namespace

// Tests that publications outlive publishers.
TEST_F(ServiceInstancePublisherServiceImplTests, PublicationLifetime) {
  // Instantiate |Mdns| so we can register a publisher with it.
  TestTransceiver transceiver;
  Mdns mdns(transceiver);
  bool ready_callback_called = false;
  mdns.Start(nullptr, DnsName("TestHostName"), /* perform probe */ false,
             [&ready_callback_called]() {
               // Ready callback.
               ready_callback_called = true;
             },
             {});

  // Create the publisher bound to the |publisher_ptr| channel.
  fuchsia::net::mdns::ServiceInstancePublisherPtr publisher_ptr;
  bool delete_callback_called = false;
  auto under_test = std::make_unique<ServiceInstancePublisherServiceImpl>(
      mdns, publisher_ptr.NewRequest(), [&delete_callback_called]() {
        // Delete callback.
        delete_callback_called = true;
      });

  // Expect that the |Mdns| instance is ready and the publisher has not requested deletion.
  RunLoopUntilIdle();
  EXPECT_TRUE(ready_callback_called);
  EXPECT_FALSE(delete_callback_called);

  // Instantiate a publisher.
  fuchsia::net::mdns::ServiceInstancePublicationResponderHandle responder_handle;
  fidl::Binding<fuchsia::net::mdns::ServiceInstancePublicationResponder> binding(
      this, responder_handle.NewRequest());
  zx_status_t binding_status = ZX_OK;
  binding.set_error_handler([&binding_status](zx_status_t status) { binding_status = status; });

  // Register the publisher with the |Mdns| instance.
  publisher_ptr->PublishServiceInstance(
      "_testservice._tcp.", "TestInstanceName",
      fuchsia::net::mdns::ServiceInstancePublicationOptions(), std::move(responder_handle),
      [](fuchsia::net::mdns::ServiceInstancePublisher_PublishServiceInstance_Result result) {});

  // Expect the responder binding is fine and the publisher has not requested deletion.
  RunLoopUntilIdle();
  EXPECT_EQ(ZX_OK, binding_status);
  EXPECT_FALSE(delete_callback_called);

  // Close the publisher channel. Expect that the responder binding is fine and the publisher has
  // requested deletion.
  publisher_ptr = nullptr;
  RunLoopUntilIdle();
  EXPECT_EQ(ZX_OK, binding_status);
  EXPECT_TRUE(delete_callback_called);

  // Actually delete the publisher as requested by the delete callback. Expect that the binding is
  // fine.
  under_test = nullptr;
  RunLoopUntilIdle();
  EXPECT_EQ(ZX_OK, binding_status);

  binding.Close(ZX_ERR_PEER_CLOSED);
  RunLoopUntilIdle();
}

// Tests that |OnPublication| responses of |DO_NOT_RESPOND| don't prevent subsequent
// |OnPublication| requests from being sent (regression test).
TEST_F(ServiceInstancePublisherServiceImplTests, DoNotRespond) {
  // Instantiate |Mdns| so we can register a publisher with it.
  TestTransceiver transceiver;
  Mdns mdns(transceiver);
  bool ready_callback_called = false;
  mdns.Start(nullptr, DnsName("TestHostName"), /* perform probe */ false,
             [&ready_callback_called]() {
               // Ready callback.
               ready_callback_called = true;
             },
             {});

  // Create the publisher bound to the |publisher_ptr| channel.
  fuchsia::net::mdns::ServiceInstancePublisherPtr publisher_ptr;
  auto under_test = std::make_unique<ServiceInstancePublisherServiceImpl>(
      mdns, publisher_ptr.NewRequest(), []() {});

  // Expect that the |Mdns| instance is ready.
  RunLoopUntilIdle();
  EXPECT_TRUE(ready_callback_called);

  // Instantiate a publisher.
  fuchsia::net::mdns::ServiceInstancePublicationResponderHandle responder_handle;
  fidl::Binding<fuchsia::net::mdns::ServiceInstancePublicationResponder> binding(
      this, responder_handle.NewRequest());
  zx_status_t binding_status = ZX_OK;
  binding.set_error_handler([&binding_status](zx_status_t status) { binding_status = status; });

  // Register the publisher with the |Mdns| instance and wait for the initial probe to complete.
  bool published = false;
  publisher_ptr->PublishServiceInstance(
      "_testservice._tcp.", "TestInstanceName",
      fuchsia::net::mdns::ServiceInstancePublicationOptions(), std::move(responder_handle),
      [&published](
          fuchsia::net::mdns::ServiceInstancePublisher_PublishServiceInstance_Result result) {
        EXPECT_TRUE(result.is_response());
        published = true;
      });

  // Expect the responder binding is fine.
  RunLoopUntil([&published] { return published; });
  RunLoopUntilIdle();
  EXPECT_EQ(ZX_OK, binding_status);

  // Expect one |OnPublication| request for the initial announcement. We answer with
  // |DO_NOT_RESPOND|.
  EXPECT_EQ(1u, on_publication_request_count());

  // Ask for two reannouncements.
  binding.events().Reannounce();
  binding.events().Reannounce();

  // Expect the responder binding is fine.
  RunLoopUntilIdle();
  EXPECT_EQ(ZX_OK, binding_status);

  // Expect two more |OnPublication| requests for the reannouncements. Prior to the fix,
  // we were seeing only one request here, because request throttling was not handling
  // |DO_NOT_RESPOND| correctly.
  EXPECT_EQ(2u, on_publication_request_count());

  publisher_ptr = nullptr;
  binding.Close(ZX_ERR_PEER_CLOSED);
  RunLoopUntilIdle();
}

// Tests that closing the responder connection during GetPublication doesn't delete
// ResponderPublisher until GetPublicationNow completes.
TEST_F(ServiceInstancePublisherServiceImplTests, DisconnectionDuringGetPublication) {
  // Instantiate |Mdns| so we can register a publisher with it.
  TestTransceiver transceiver;
  Mdns mdns(transceiver);
  bool ready_callback_called = false;
  mdns.Start(nullptr, DnsName("TestHostName"), /* perform probe */ false,
             [&ready_callback_called]() {
               // Ready callback.
               ready_callback_called = true;
             },
             {});

  // Create the publisher bound to the |publisher_ptr| channel.
  fuchsia::net::mdns::ServiceInstancePublisherPtr publisher_ptr;
  bool delete_callback_called = false;
  auto under_test = std::make_unique<ServiceInstancePublisherServiceImpl>(
      mdns, publisher_ptr.NewRequest(), [&delete_callback_called]() {
        // Delete callback.
        delete_callback_called = true;
      });

  // Expect that the |Mdns| instance is ready.
  RunLoopUntilIdle();
  EXPECT_TRUE(ready_callback_called);

  // Instantiate a responder.
  fuchsia::net::mdns::ServiceInstancePublicationResponderHandle responder_handle;
  fidl::Binding<fuchsia::net::mdns::ServiceInstancePublicationResponder> binding(
      this, responder_handle.NewRequest());

  // Close the responder binding when OnPublication is invoked.
  set_on_publication_handler([&binding]() { binding.Unbind(); });

  // Register the publisher with the |Mdns| instance and wait for the initial probe to complete.
  bool callback_called = false;
  publisher_ptr->PublishServiceInstance(
      "_testservice._tcp.", "TestInstanceName",
      fuchsia::net::mdns::ServiceInstancePublicationOptions(), std::move(responder_handle),
      [&callback_called](
          fuchsia::net::mdns::ServiceInstancePublisher_PublishServiceInstance_Result result) {
        EXPECT_TRUE(result.is_response());
        callback_called = true;
      });

  RunLoopUntil([&callback_called] { return callback_called; });
  RunLoopUntilIdle();

  // The publisher callback should be called and OnPublication should have run and disconnected.
  EXPECT_TRUE(callback_called);
  EXPECT_EQ(1u, on_publication_request_count());

  // Clean up.
  set_on_publication_handler(nullptr);
  publisher_ptr = nullptr;
  RunLoopUntilIdle();
}

// Tests that queries with invalid UTF-8 subtypes are ignored.
TEST_F(ServiceInstancePublisherServiceImplTests, InvalidSubtypeUtf8) {
  // Instantiate |Mdns| so we can register a publisher with it.
  TestTransceiver transceiver;
  Mdns mdns(transceiver);
  bool ready_callback_called = false;
  mdns.Start(nullptr, DnsName("TestHostName"), /* perform probe */ false,
             [&ready_callback_called]() {
               // Ready callback.
               ready_callback_called = true;
             },
             {});

  // Create the publisher bound to the |publisher_ptr| channel.
  fuchsia::net::mdns::ServiceInstancePublisherPtr publisher_ptr;
  auto under_test = std::make_unique<ServiceInstancePublisherServiceImpl>(
      mdns, publisher_ptr.NewRequest(), []() {});

  // Expect that the |Mdns| instance is ready.
  RunLoopUntilIdle();
  EXPECT_TRUE(ready_callback_called);

  // Instantiate a responder.
  fuchsia::net::mdns::ServiceInstancePublicationResponderHandle responder_handle;
  fidl::Binding<fuchsia::net::mdns::ServiceInstancePublicationResponder> binding(
      this, responder_handle.NewRequest());
  zx_status_t binding_status = ZX_OK;
  binding.set_error_handler([&binding_status](zx_status_t status) { binding_status = status; });

  // Register the publisher with the |Mdns| instance and wait for the initial probe to complete.
  bool published = false;
  publisher_ptr->PublishServiceInstance(
      "_testservice._tcp.", "TestInstanceName",
      fuchsia::net::mdns::ServiceInstancePublicationOptions(), std::move(responder_handle),
      [&published](
          fuchsia::net::mdns::ServiceInstancePublisher_PublishServiceInstance_Result result) {
        EXPECT_TRUE(result.is_response());
        published = true;
      });

  // Run the loop until the initial probe and announcement are done.
  RunLoopUntil([&published] { return published; });
  RunLoopUntilIdle();
  EXPECT_EQ(ZX_OK, binding_status);

  // Discard the initial announcement callback count.
  EXPECT_EQ(1u, on_publication_request_count());

  // Inject a query for an invalid UTF-8 subtype: "\xff" (which is invalid UTF-8).
  // The service name is "_testservice._tcp.", and subtype suffix is "._sub.".
  // So the full question name is: "\xff._sub._testservice._tcp.local."
  DnsName question_name =
      DnsName("\xff").append("_sub").append("_testservice").append("_tcp").append("local");
  transceiver.InjectQuestion(question_name, DnsType::kPtr);

  RunLoopUntilIdle();

  // Expect no OnPublication requests, since the subtype was invalid UTF-8.
  EXPECT_EQ(0u, on_publication_request_count());

  publisher_ptr = nullptr;
  binding.Close(ZX_ERR_PEER_CLOSED);
  RunLoopUntilIdle();
}

// Tests that the number of queued publications is capped at kMaxPublicationsInQueue (1000).
TEST_F(ServiceInstancePublisherServiceImplTests, MaxPublicationsInQueue) {
  set_auto_respond(false);

  // Instantiate |Mdns| so we can register a publisher with it.
  TestTransceiver transceiver;
  Mdns mdns(transceiver);
  bool ready_callback_called = false;
  mdns.Start(nullptr, DnsName("TestHostName"), /* perform probe */ false,
             [&ready_callback_called]() {
               // Ready callback.
               ready_callback_called = true;
             },
             {});

  // Create the publisher bound to the |publisher_ptr| channel.
  fuchsia::net::mdns::ServiceInstancePublisherPtr publisher_ptr;
  auto under_test = std::make_unique<ServiceInstancePublisherServiceImpl>(
      mdns, publisher_ptr.NewRequest(), []() {});

  // Expect that the |Mdns| instance is ready.
  RunLoopUntilIdle();
  EXPECT_TRUE(ready_callback_called);

  // Instantiate a responder.
  fuchsia::net::mdns::ServiceInstancePublicationResponderHandle responder_handle;
  fidl::Binding<fuchsia::net::mdns::ServiceInstancePublicationResponder> binding(
      this, responder_handle.NewRequest());
  zx_status_t binding_status = ZX_OK;
  binding.set_error_handler([&binding_status](zx_status_t status) { binding_status = status; });

  // Register the publisher with the |Mdns| instance and wait for the initial probe to complete.
  bool published = false;
  publisher_ptr->PublishServiceInstance(
      "_testservice._tcp.", "TestInstanceName",
      fuchsia::net::mdns::ServiceInstancePublicationOptions(), std::move(responder_handle),
      [&published](
          fuchsia::net::mdns::ServiceInstancePublisher_PublishServiceInstance_Result result) {
        EXPECT_TRUE(result.is_response());
        published = true;
      });

  // Run loop for initial probe and announcement.
  RunLoopUntil([&published] { return published; });
  RunLoopUntilIdle();
  EXPECT_EQ(ZX_OK, binding_status);

  // First OnPublication call is active (calls in progress = 1).
  EXPECT_EQ(1u, on_publication_request_count());
  EXPECT_EQ(1u, pending_publication_callbacks().size());

  // Second OnPublication call (calls in progress = 2, max in progress).
  binding.events().Reannounce();
  RunLoopUntilIdle();
  EXPECT_EQ(1u, on_publication_request_count());
  EXPECT_EQ(2u, pending_publication_callbacks().size());

  // Queue 1000 publications (kMaxPublicationsInQueue).
  for (size_t i = 0; i < 1000; ++i) {
    binding.events().Reannounce();
  }
  RunLoopUntilIdle();

  // None of these 1000 reannouncements should result in OnPublication calls yet,
  // because calls in progress is already at the maximum of 2.
  EXPECT_EQ(0u, on_publication_request_count());

  // Send one more reannouncement beyond the queue capacity limit.
  binding.events().Reannounce();
  RunLoopUntilIdle();

  // It should be dropped, so still no new OnPublication calls.
  EXPECT_EQ(0u, on_publication_request_count());

  // Complete one of the 2 in-progress calls.
  pending_publication_callbacks().front()(
      fpromise::error(fuchsia::net::mdns::OnPublicationError::DO_NOT_RESPOND));
  pending_publication_callbacks().erase(pending_publication_callbacks().begin());
  RunLoopUntilIdle();

  // Now 1 call from the queue should be processed, invoking OnPublication once.
  EXPECT_EQ(1u, on_publication_request_count());
  EXPECT_EQ(2u, pending_publication_callbacks().size());

  // Complete all remaining pending callbacks to cleanly shut down.
  while (!pending_publication_callbacks().empty()) {
    pending_publication_callbacks().front()(
        fpromise::error(fuchsia::net::mdns::OnPublicationError::DO_NOT_RESPOND));
    pending_publication_callbacks().erase(pending_publication_callbacks().begin());
    RunLoopUntilIdle();
  }

  publisher_ptr = nullptr;
  binding.Close(ZX_ERR_PEER_CLOSED);
  RunLoopUntilIdle();
}

// Tests that |perform_probe=false| is ignored and a conflicting instance on the subnet is rejected
// with |ALREADY_PUBLISHED_ON_SUBNET| without sending any announcement or goodbye records.
TEST_F(ServiceInstancePublisherServiceImplTests, AlwaysProbesWhenPerformProbeFalseConflict) {
  const DnsName kInstanceFullName("TestInstanceName._testservice._tcp.local.");
  const DnsName kHostFullName("TestHostName.local.");
  set_publication_port(1234);

  TestTransceiver transceiver;
  Mdns mdns(transceiver);
  bool ready_callback_called = false;
  mdns.Start(nullptr, DnsName("TestHostName"), /*perform_address_probe=*/false,
             [&ready_callback_called] { ready_callback_called = true; }, {});

  fuchsia::net::mdns::ServiceInstancePublisherPtr publisher_ptr;
  auto under_test = std::make_unique<ServiceInstancePublisherServiceImpl>(
      mdns, publisher_ptr.NewRequest(), [] {});

  RunLoopUntilIdle();
  ASSERT_TRUE(ready_callback_called);

  fuchsia::net::mdns::ServiceInstancePublicationResponderHandle responder_handle;
  fidl::Binding<fuchsia::net::mdns::ServiceInstancePublicationResponder> binding(
      this, responder_handle.NewRequest());

  fuchsia::net::mdns::ServiceInstancePublicationOptions options;
  options.set_perform_probe(false);

  std::optional<fuchsia::net::mdns::ServiceInstancePublisher_PublishServiceInstance_Result>
      publish_result;
  publisher_ptr->PublishServiceInstance(
      "_testservice._tcp.", "TestInstanceName", std::move(options), std::move(responder_handle),
      [&publish_result](
          fuchsia::net::mdns::ServiceInstancePublisher_PublishServiceInstance_Result result) {
        publish_result = std::move(result);
      });

  // Requesting a reannouncement while probing is underway must not emit records either.
  binding.events().Reannounce();

  RunLoopUntilIdle();
  EXPECT_FALSE(publish_result.has_value());
  EXPECT_EQ(0u, on_publication_request_count());
  ExpectNoResponseMessages(transceiver.sent_messages());

  // Wait for the first probe and confirm only probe queries have been sent.
  RunLoopUntil([&transceiver] { return !transceiver.sent_messages().empty(); });
  EXPECT_FALSE(publish_result.has_value());
  EXPECT_EQ(0u, on_publication_request_count());
  for (const auto& message : transceiver.sent_messages()) {
    ExpectProbeMessage(message, kInstanceFullName, kHostFullName);
  }

  // Simulate another host on the subnet defending the instance name.
  transceiver.InjectConflictingSrv(kInstanceFullName, DnsName("OtherHost.local."), 4321);

  RunLoopUntil([&publish_result] { return publish_result.has_value(); });
  RunLoopUntilIdle();

  ASSERT_TRUE(publish_result.has_value());
  ASSERT_TRUE(publish_result->is_err());
  EXPECT_EQ(fuchsia::net::mdns::PublishServiceInstanceError::ALREADY_PUBLISHED_ON_SUBNET,
            publish_result->err());
  EXPECT_EQ(0u, on_publication_request_count());

  // Subsequent queries and closing the responder must not emit responses or goodbyes.
  transceiver.InjectQuestion(DnsName("_testservice._tcp.local."), DnsType::kPtr);
  RunLoopUntilIdle();
  EXPECT_EQ(0u, on_publication_request_count());

  publisher_ptr = nullptr;
  binding.Close(ZX_ERR_PEER_CLOSED);
  RunLoopUntilIdle();
  ExpectNoResponseMessages(transceiver.sent_messages());
}

// Tests that |perform_probe=false| is also ignored for proxy-host |ServiceInstancePublisher|
// instances.
TEST_F(ServiceInstancePublisherServiceImplTests, AlwaysProbesForProxyHostWhenPerformProbeFalse) {
  const DnsName kInstanceFullName("TestInstanceName._testservice._tcp.local.");
  const DnsName kProxyHostName("ProxyHost");
  const DnsName kProxyHostFullName("ProxyHost.local.");
  set_publication_port(1234);

  TestTransceiver transceiver;
  Mdns mdns(transceiver);
  bool ready_callback_called = false;
  mdns.Start(nullptr, DnsName("TestHostName"), /*perform_address_probe=*/false,
             [&ready_callback_called] { ready_callback_called = true; }, {});

  fuchsia::net::mdns::ServiceInstancePublisherPtr publisher_ptr;
  auto under_test = std::make_unique<ServiceInstancePublisherServiceImpl>(
      mdns, kProxyHostName, std::vector<inet::IpAddress>{inet::IpAddress(192, 168, 1, 200)},
      Media::kBoth, IpVersions::kBoth, publisher_ptr.NewRequest(), [] {});

  RunLoopUntilIdle();
  ASSERT_TRUE(ready_callback_called);

  fuchsia::net::mdns::ServiceInstancePublicationResponderHandle responder_handle;
  fidl::Binding<fuchsia::net::mdns::ServiceInstancePublicationResponder> binding(
      this, responder_handle.NewRequest());

  fuchsia::net::mdns::ServiceInstancePublicationOptions options;
  options.set_perform_probe(false);

  std::optional<fuchsia::net::mdns::ServiceInstancePublisher_PublishServiceInstance_Result>
      publish_result;
  publisher_ptr->PublishServiceInstance(
      "_testservice._tcp.", "TestInstanceName", std::move(options), std::move(responder_handle),
      [&publish_result](
          fuchsia::net::mdns::ServiceInstancePublisher_PublishServiceInstance_Result result) {
        publish_result = std::move(result);
      });

  RunLoopUntil([&transceiver] { return !transceiver.sent_messages().empty(); });
  EXPECT_FALSE(publish_result.has_value());
  EXPECT_EQ(0u, on_publication_request_count());
  for (const auto& message : transceiver.sent_messages()) {
    ExpectProbeMessage(message, kInstanceFullName, kProxyHostFullName);
  }

  transceiver.InjectConflictingSrv(kInstanceFullName, DnsName("OtherHost.local."), 4321);

  RunLoopUntil([&publish_result] { return publish_result.has_value(); });
  RunLoopUntilIdle();

  ASSERT_TRUE(publish_result.has_value());
  ASSERT_TRUE(publish_result->is_err());
  EXPECT_EQ(fuchsia::net::mdns::PublishServiceInstanceError::ALREADY_PUBLISHED_ON_SUBNET,
            publish_result->err());
  EXPECT_EQ(0u, on_publication_request_count());

  publisher_ptr = nullptr;
  binding.Close(ZX_ERR_PEER_CLOSED);
  RunLoopUntilIdle();
  ExpectNoResponseMessages(transceiver.sent_messages());
}

// Tests that when |perform_probe=false| and there is no conflict, all three probe messages are
// sent before the publication succeeds and the initial announcement is transmitted.
TEST_F(ServiceInstancePublisherServiceImplTests, AlwaysProbesWhenPerformProbeFalseNoConflict) {
  const DnsName kServiceFullName("_testservice._tcp.local.");
  const DnsName kInstanceFullName("TestInstanceName._testservice._tcp.local.");
  const DnsName kHostFullName("TestHostName.local.");
  constexpr uint16_t kPort = 1234;
  set_publication_port(kPort);

  TestTransceiver transceiver;
  Mdns mdns(transceiver);
  bool ready_callback_called = false;
  mdns.Start(nullptr, DnsName("TestHostName"), /*perform_address_probe=*/false,
             [&ready_callback_called] { ready_callback_called = true; }, {});

  fuchsia::net::mdns::ServiceInstancePublisherPtr publisher_ptr;
  auto under_test = std::make_unique<ServiceInstancePublisherServiceImpl>(
      mdns, publisher_ptr.NewRequest(), [] {});

  RunLoopUntilIdle();
  ASSERT_TRUE(ready_callback_called);

  fuchsia::net::mdns::ServiceInstancePublicationResponderHandle responder_handle;
  fidl::Binding<fuchsia::net::mdns::ServiceInstancePublicationResponder> binding(
      this, responder_handle.NewRequest());

  fuchsia::net::mdns::ServiceInstancePublicationOptions options;
  options.set_perform_probe(false);

  std::optional<fuchsia::net::mdns::ServiceInstancePublisher_PublishServiceInstance_Result>
      publish_result;
  publisher_ptr->PublishServiceInstance(
      "_testservice._tcp.", "TestInstanceName", std::move(options), std::move(responder_handle),
      [&publish_result](
          fuchsia::net::mdns::ServiceInstancePublisher_PublishServiceInstance_Result result) {
        publish_result = std::move(result);
      });

  RunLoopUntilIdle();
  EXPECT_FALSE(publish_result.has_value());
  EXPECT_EQ(0u, on_publication_request_count());
  ExpectNoResponseMessages(transceiver.sent_messages());

  RunLoopUntil([&publish_result] { return publish_result.has_value(); });
  RunLoopUntilIdle();

  ASSERT_TRUE(publish_result.has_value());
  ASSERT_TRUE(publish_result->is_response());
  EXPECT_EQ(1u, on_publication_request_count());

  const auto& messages = transceiver.sent_messages();
  ASSERT_EQ(4u, messages.size());
  for (size_t i = 0; i < 3; ++i) {
    ExpectProbeMessage(messages[i], kInstanceFullName, kHostFullName);
  }

  const DnsMessage& announcement = messages[3];
  EXPECT_TRUE(announcement.header_.response());
  EXPECT_TRUE(announcement.header_.authoritative_answer());
  EXPECT_TRUE(announcement.questions_.empty());
  ASSERT_EQ(1u, announcement.answers_.size());
  EXPECT_EQ(kServiceFullName, announcement.answers_[0]->name_);
  EXPECT_EQ(DnsType::kPtr, announcement.answers_[0]->type_);
  EXPECT_EQ(kInstanceFullName, announcement.answers_[0]->ptr_.pointer_domain_name_);

  bool saw_srv = false;
  bool saw_txt = false;
  for (const auto& resource : announcement.additionals_) {
    if (resource->type_ == DnsType::kSrv && resource->name_ == kInstanceFullName) {
      saw_srv = true;
      EXPECT_TRUE(resource->cache_flush_);
      EXPECT_EQ(inet::IpPort::From_uint16_t(kPort), resource->srv_.port_);
      EXPECT_EQ(kHostFullName, resource->srv_.target_);
    } else if (resource->type_ == DnsType::kTxt && resource->name_ == kInstanceFullName) {
      saw_txt = true;
      EXPECT_TRUE(resource->cache_flush_);
    }
  }
  EXPECT_TRUE(saw_srv);
  EXPECT_TRUE(saw_txt);

  publisher_ptr = nullptr;
  binding.Close(ZX_ERR_PEER_CLOSED);
  RunLoopUntilIdle();
}

}  // namespace test
}  // namespace mdns
