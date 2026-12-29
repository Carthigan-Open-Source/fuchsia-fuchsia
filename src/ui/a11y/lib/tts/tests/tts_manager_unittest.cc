// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/a11y/lib/tts/tts_manager.h"

#include <fidl/fuchsia.accessibility.tts/cpp/fidl.h>
#include <lib/fidl/txn_header.h>
#include <lib/sys/cpp/testing/component_context_provider.h>

#include <memory>
#include <optional>
#include <string>
#include <utility>
#include <vector>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"

namespace a11y {
namespace {

template <typename Result>
testing::AssertionResult IsDomainError(const Result& result,
                                       fuchsia_accessibility_tts::Error expected) {
  if (!result.is_error()) {
    return testing::AssertionFailure() << "expected error, got ok";
  }
  if (!result.error_value().is_domain_error()) {
    return testing::AssertionFailure()
           << "expected domain error, got framework error: "
           << result.error_value().framework_error().FormatDescription();
  }
  if (result.error_value().domain_error() != expected) {
    return testing::AssertionFailure()
           << "expected domain error " << std::to_underlying(expected) << ", got "
           << std::to_underlying(result.error_value().domain_error());
  }
  return testing::AssertionSuccess();
}

class RecordingEventHandler : public fidl::AsyncEventHandler<fuchsia_accessibility_tts::Engine> {
 public:
  void on_fidl_error(fidl::UnbindInfo error) override {
    unbound = true;
    unbind_info = error;
  }

  bool unbound = false;
  std::optional<fidl::UnbindInfo> unbind_info;
};

// Fake engine class to listen for incoming requests by the Tts Manager.
class FakeEngine : public fidl::Server<fuchsia_accessibility_tts::Engine> {
 public:
  FakeEngine() = default;
  ~FakeEngine() override { Disconnect(); }

  fidl::ClientEnd<fuchsia_accessibility_tts::Engine> GetClientEnd(async_dispatcher_t* dispatcher) {
    auto [client_end, server_end] = fidl::Endpoints<fuchsia_accessibility_tts::Engine>::Create();
    bindings_.AddBinding(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure);
    return std::move(client_end);
  }

  // Disconnects this fake Engine. All bindings are closed and pending completers are dropped after
  // unbinding so tests can simulate mid-call disconnects without panicking on unanswered
  // completers.
  void Disconnect() {
    bindings_.RemoveAll();
    pending_enqueue_completers_.clear();
    pending_speak_completers_.clear();
    pending_cancel_completers_.clear();
  }

  // When true, incoming requests store their async completers without replying.
  void SetDeferReplies(bool defer_replies) { defer_replies_ = defer_replies; }

  // Configures a domain error to return from Enqueue() when replies are not deferred.
  void SetEnqueueError(std::optional<fuchsia_accessibility_tts::Error> error) {
    enqueue_error_ = error;
  }

  // Configures a domain error to return from Speak() when replies are not deferred.
  void SetSpeakError(std::optional<fuchsia_accessibility_tts::Error> error) {
    speak_error_ = error;
  }

  size_t PendingEnqueueCount() const { return pending_enqueue_completers_.size(); }
  size_t PendingSpeakCount() const { return pending_speak_completers_.size(); }
  size_t PendingCancelCount() const { return pending_cancel_completers_.size(); }

  // Examine the utterances received via Enqueue() calls.
  const std::vector<fuchsia_accessibility_tts::Utterance>& ExamineUtterances() const {
    return utterances_;
  }

  // Returns true if a call to Cancel() was made to this object. False otherwise.
  bool ReceivedCancel() const { return received_cancel_; }

  // Returns true if a call to Speak() was made to this object. False otherwise.
  bool ReceivedSpeak() const { return received_speak_; }

 private:
  // |fuchsia_accessibility_tts::Engine|
  void Enqueue(EnqueueRequest& request, EnqueueCompleter::Sync& completer) override {
    utterances_.emplace_back(std::move(request.utterance()));
    if (defer_replies_) {
      pending_enqueue_completers_.push_back(completer.ToAsync());
      return;
    }
    if (enqueue_error_.has_value()) {
      completer.Reply(fit::error(*enqueue_error_));
    } else {
      completer.Reply(fit::ok());
    }
  }

  // |fuchsia_accessibility_tts::Engine|
  void Speak(SpeakCompleter::Sync& completer) override {
    received_speak_ = true;
    if (defer_replies_) {
      pending_speak_completers_.push_back(completer.ToAsync());
      return;
    }
    utterances_.clear();
    if (speak_error_.has_value()) {
      completer.Reply(fit::error(*speak_error_));
    } else {
      completer.Reply(fit::ok());
    }
  }

  // |fuchsia_accessibility_tts::Engine|
  void Cancel(CancelCompleter::Sync& completer) override {
    received_cancel_ = true;
    if (defer_replies_) {
      pending_cancel_completers_.push_back(completer.ToAsync());
      return;
    }
    utterances_.clear();
    completer.Reply();
  }

  fidl::ServerBindingGroup<fuchsia_accessibility_tts::Engine> bindings_;

  bool defer_replies_ = false;
  std::optional<fuchsia_accessibility_tts::Error> enqueue_error_;
  std::optional<fuchsia_accessibility_tts::Error> speak_error_;
  std::vector<EnqueueCompleter::Async> pending_enqueue_completers_;
  std::vector<SpeakCompleter::Async> pending_speak_completers_;
  std::vector<CancelCompleter::Async> pending_cancel_completers_;

  // Utterances received via Enqueue() calls.
  std::vector<fuchsia_accessibility_tts::Utterance> utterances_;
  // Whether a Cancel() call was made.
  bool received_cancel_ = false;
  // Whether a Speak() call was made.
  bool received_speak_ = false;
};

class TtsManagerTest : public gtest::TestLoopFixture {
 protected:
  void SetUp() override {
    tts_manager_ = std::make_unique<TtsManager>(context_provider_.context());
    tts_manager_->RegisterTTSEngineReadyCallback([]() {});
  }

  fidl::Client<fuchsia_accessibility_tts::Engine> OpenSpeaker(
      fidl::AsyncEventHandler<fuchsia_accessibility_tts::Engine>* event_handler = nullptr) {
    auto [client_end, server_end] = fidl::Endpoints<fuchsia_accessibility_tts::Engine>::Create();
    EXPECT_TRUE(tts_manager_->OpenEngine(std::move(server_end)).is_ok());
    return fidl::Client<fuchsia_accessibility_tts::Engine>(std::move(client_end), dispatcher(),
                                                           event_handler);
  }

  fidl::Result<fuchsia_accessibility_tts::Engine::Enqueue> EnqueueAndWait(
      fidl::Client<fuchsia_accessibility_tts::Engine>& speaker,
      std::string message = "hello world") {
    bool replied = false;
    fidl::Result<fuchsia_accessibility_tts::Engine::Enqueue> out =
        fit::error(fidl::Status::TransportError(ZX_ERR_TIMED_OUT));
    fuchsia_accessibility_tts::Utterance utterance;
    utterance.message(std::move(message));
    speaker->Enqueue({{.utterance = std::move(utterance)}}).Then([&replied, &out](auto& result) {
      replied = true;
      out = result;
    });
    RunLoopUntilIdle();
    EXPECT_TRUE(replied);
    return out;
  }

  fidl::Result<fuchsia_accessibility_tts::Engine::Speak> SpeakAndWait(
      fidl::Client<fuchsia_accessibility_tts::Engine>& speaker) {
    bool replied = false;
    fidl::Result<fuchsia_accessibility_tts::Engine::Speak> out =
        fit::error(fidl::Status::TransportError(ZX_ERR_TIMED_OUT));
    speaker->Speak().Then([&replied, &out](auto& result) {
      replied = true;
      out = result;
    });
    RunLoopUntilIdle();
    EXPECT_TRUE(replied);
    return out;
  }

  fidl::Result<fuchsia_accessibility_tts::Engine::Cancel> CancelAndWait(
      fidl::Client<fuchsia_accessibility_tts::Engine>& speaker) {
    bool replied = false;
    fidl::Result<fuchsia_accessibility_tts::Engine::Cancel> out =
        fit::error(fidl::Status::TransportError(ZX_ERR_TIMED_OUT));
    speaker->Cancel().Then([&replied, &out](auto& result) {
      replied = true;
      out = result;
    });
    RunLoopUntilIdle();
    EXPECT_TRUE(replied);
    return out;
  }

  sys::testing::ComponentContextProvider context_provider_;
  std::unique_ptr<TtsManager> tts_manager_;
};

TEST_F(TtsManagerTest, RegistersOnlyOneSpeaker) {
  // This test makes sure that only one speaker can start using a Tts Engine.
  auto speaker_1 = OpenSpeaker();
  RunLoopUntilIdle();
  // Attempts to connect a second speaker will fail.
  auto [client_end_2, server_end_2] = fidl::Endpoints<fuchsia_accessibility_tts::Engine>::Create();
  auto result = tts_manager_->OpenEngine(std::move(server_end_2));
  ASSERT_TRUE(result.is_error());
  EXPECT_EQ(fuchsia_accessibility_tts::Error::kBusy, result.error_value());
  RunLoopUntilIdle();
}

TEST_F(TtsManagerTest, RegistersOnlyOneEngine) {
  // This test makes sure that only one engine can register itself with the Tts manager.
  FakeEngine fake_engine_1;
  EXPECT_TRUE(
      tts_manager_->RegisterEngineForTesting(fake_engine_1.GetClientEnd(dispatcher())).is_ok());
  RunLoopUntilIdle();
  // Attempts to connect a second engine will fail.
  FakeEngine fake_engine_2;
  auto result = tts_manager_->RegisterEngineForTesting(fake_engine_2.GetClientEnd(dispatcher()));
  ASSERT_TRUE(result.is_error());
  EXPECT_EQ(fuchsia_accessibility_tts::Error::kBusy, result.error_value());
  RunLoopUntilIdle();
}

TEST_F(TtsManagerTest, ReopensEngineAfterSpeakerDisconnects) {
  fidl::Client<fuchsia_accessibility_tts::Engine> speaker_1 = OpenSpeaker();
  RunLoopUntilIdle();

  // Drop the first speaker and let the server close handler reset `engine_binding_`.
  speaker_1 = {};
  RunLoopUntilIdle();

  fidl::Client<fuchsia_accessibility_tts::Engine> speaker_2 = OpenSpeaker();
  FakeEngine fake_engine;
  EXPECT_TRUE(
      tts_manager_->RegisterEngineForTesting(fake_engine.GetClientEnd(dispatcher())).is_ok());
  RunLoopUntilIdle();

  EXPECT_TRUE(EnqueueAndWait(speaker_2, "reopened").is_ok());
  ASSERT_EQ(fake_engine.ExamineUtterances().size(), 1u);
  EXPECT_EQ(fake_engine.ExamineUtterances()[0].message(), "reopened");
}

TEST_F(TtsManagerTest, CloseEngineAllowsImmediateRebind) {
  fidl::Client<fuchsia_accessibility_tts::Engine> speaker_1 = OpenSpeaker();
  RunLoopUntilIdle();

  tts_manager_->CloseEngine();

  // Immediately rebinding without spinning the loop should succeed.
  fidl::Client<fuchsia_accessibility_tts::Engine> speaker_2 = OpenSpeaker();
  RunLoopUntilIdle();

  auto [duplicate_client_end, duplicate_server_end] =
      fidl::Endpoints<fuchsia_accessibility_tts::Engine>::Create();
  auto duplicate_result = tts_manager_->OpenEngine(std::move(duplicate_server_end));
  ASSERT_TRUE(duplicate_result.is_error());
  EXPECT_EQ(fuchsia_accessibility_tts::Error::kBusy, duplicate_result.error_value());
}

TEST_F(TtsManagerTest, ForwardsEngineOperations) {
  // This test makes sure that once there is a speaker and an engine registered,
  // the operations requested by the speaker are forwarded to the engine.
  fidl::Client<fuchsia_accessibility_tts::Engine> speaker = OpenSpeaker();
  RunLoopUntilIdle();
  // Now, registers the fake engine.
  FakeEngine fake_engine;
  EXPECT_TRUE(
      tts_manager_->RegisterEngineForTesting(fake_engine.GetClientEnd(dispatcher())).is_ok());
  RunLoopUntilIdle();
  EXPECT_TRUE(EnqueueAndWait(speaker, "hello world").is_ok());
  // Examine sent utterance.
  ASSERT_EQ(fake_engine.ExamineUtterances().size(), 1u);
  EXPECT_EQ(fake_engine.ExamineUtterances()[0].message(), "hello world");
  EXPECT_TRUE(SpeakAndWait(speaker).is_ok());
  EXPECT_TRUE(fake_engine.ReceivedSpeak());
  EXPECT_TRUE(CancelAndWait(speaker).is_ok());
  EXPECT_TRUE(fake_engine.ReceivedCancel());
}

TEST_F(TtsManagerTest, ForwardsDomainErrors) {
  fidl::Client<fuchsia_accessibility_tts::Engine> speaker = OpenSpeaker();
  FakeEngine fake_engine;
  fake_engine.SetEnqueueError(fuchsia_accessibility_tts::Error::kOutOfRange);
  fake_engine.SetSpeakError(fuchsia_accessibility_tts::Error::kOutOfRange);
  EXPECT_TRUE(
      tts_manager_->RegisterEngineForTesting(fake_engine.GetClientEnd(dispatcher())).is_ok());
  RunLoopUntilIdle();

  EXPECT_TRUE(IsDomainError(EnqueueAndWait(speaker, "hello world"),
                            fuchsia_accessibility_tts::Error::kOutOfRange));
  EXPECT_TRUE(IsDomainError(SpeakAndWait(speaker), fuchsia_accessibility_tts::Error::kOutOfRange));
  EXPECT_TRUE(fake_engine.ReceivedSpeak());
}

TEST_F(TtsManagerTest, FailsWhenThereIsNoEngine) {
  // This test makes sure that Engine operations fail when there is no Engine
  // registered.
  fidl::Client<fuchsia_accessibility_tts::Engine> speaker = OpenSpeaker();
  RunLoopUntilIdle();
  // Now, calls some Engine operations. They should fail (or return ok for Cancel).
  EXPECT_TRUE(IsDomainError(EnqueueAndWait(speaker), fuchsia_accessibility_tts::Error::kBadState));
  EXPECT_TRUE(IsDomainError(SpeakAndWait(speaker), fuchsia_accessibility_tts::Error::kBadState));
  EXPECT_TRUE(CancelAndWait(speaker).is_ok());

  // Now, registers the fake engine.
  FakeEngine fake_engine;
  EXPECT_TRUE(
      tts_manager_->RegisterEngineForTesting(fake_engine.GetClientEnd(dispatcher())).is_ok());
  RunLoopUntilIdle();
  EXPECT_TRUE(EnqueueAndWait(speaker, "hello world").is_ok());
  // Examine sent utterance.
  ASSERT_EQ(fake_engine.ExamineUtterances().size(), 1u);
  EXPECT_EQ(fake_engine.ExamineUtterances()[0].message(), "hello world");
  EXPECT_TRUE(SpeakAndWait(speaker).is_ok());
  EXPECT_TRUE(fake_engine.ReceivedSpeak());
  EXPECT_TRUE(CancelAndWait(speaker).is_ok());
  EXPECT_TRUE(fake_engine.ReceivedCancel());

  // Disconnects the Engine.
  fake_engine.Disconnect();
  RunLoopUntilIdle();

  // Incoming requests should fail, as there is no Engine registered.
  EXPECT_TRUE(IsDomainError(EnqueueAndWait(speaker), fuchsia_accessibility_tts::Error::kBadState));
  EXPECT_TRUE(IsDomainError(SpeakAndWait(speaker), fuchsia_accessibility_tts::Error::kBadState));
  EXPECT_TRUE(CancelAndWait(speaker).is_ok());

  // Finally, registers a second Engine.
  FakeEngine fake_engine_new;
  EXPECT_TRUE(
      tts_manager_->RegisterEngineForTesting(fake_engine_new.GetClientEnd(dispatcher())).is_ok());
  RunLoopUntilIdle();
  EXPECT_TRUE(EnqueueAndWait(speaker, "hello world new").is_ok());
  // Examine sent utterance.
  ASSERT_EQ(fake_engine_new.ExamineUtterances().size(), 1u);
  EXPECT_EQ(fake_engine_new.ExamineUtterances()[0].message(), "hello world new");
}

TEST_F(TtsManagerTest, HandlesEngineDisconnectMidCall) {
  RecordingEventHandler speaker_handler;
  fidl::Client<fuchsia_accessibility_tts::Engine> speaker = OpenSpeaker(&speaker_handler);
  FakeEngine fake_engine;
  fake_engine.SetDeferReplies(true);
  EXPECT_TRUE(
      tts_manager_->RegisterEngineForTesting(fake_engine.GetClientEnd(dispatcher())).is_ok());
  RunLoopUntilIdle();

  bool enqueue_done = false;
  std::optional<fidl::Result<fuchsia_accessibility_tts::Engine::Enqueue>> enqueue_result;
  fuchsia_accessibility_tts::Utterance utterance;
  utterance.message("in flight");
  speaker->Enqueue({{.utterance = std::move(utterance)}})
      .Then([&enqueue_done, &enqueue_result](auto& result) {
        enqueue_done = true;
        enqueue_result = result;
      });

  bool speak_done = false;
  std::optional<fidl::Result<fuchsia_accessibility_tts::Engine::Speak>> speak_result;
  speaker->Speak().Then([&speak_done, &speak_result](auto& result) {
    speak_done = true;
    speak_result = result;
  });

  bool cancel_done = false;
  std::optional<fidl::Result<fuchsia_accessibility_tts::Engine::Cancel>> cancel_result;
  speaker->Cancel().Then([&cancel_done, &cancel_result](auto& result) {
    cancel_done = true;
    cancel_result = result;
  });

  RunLoopUntilIdle();
  ASSERT_EQ(fake_engine.PendingEnqueueCount(), 1u);
  ASSERT_EQ(fake_engine.PendingSpeakCount(), 1u);
  ASSERT_EQ(fake_engine.PendingCancelCount(), 1u);
  EXPECT_FALSE(enqueue_done);
  EXPECT_FALSE(speak_done);
  EXPECT_FALSE(cancel_done);

  fake_engine.Disconnect();
  RunLoopUntilIdle();

  EXPECT_FALSE(speaker_handler.unbound);
  ASSERT_TRUE(enqueue_done);
  ASSERT_TRUE(enqueue_result.has_value());
  EXPECT_TRUE(IsDomainError(*enqueue_result, fuchsia_accessibility_tts::Error::kBadState));
  ASSERT_TRUE(speak_done);
  ASSERT_TRUE(speak_result.has_value());
  EXPECT_TRUE(IsDomainError(*speak_result, fuchsia_accessibility_tts::Error::kBadState));
  ASSERT_TRUE(cancel_done);
  ASSERT_TRUE(cancel_result.has_value());
  EXPECT_TRUE(cancel_result->is_ok());

  FakeEngine fake_engine_new;
  EXPECT_TRUE(
      tts_manager_->RegisterEngineForTesting(fake_engine_new.GetClientEnd(dispatcher())).is_ok());
  RunLoopUntilIdle();
  EXPECT_TRUE(EnqueueAndWait(speaker, "recovered").is_ok());
  ASSERT_EQ(fake_engine_new.ExamineUtterances().size(), 1u);
  EXPECT_EQ(fake_engine_new.ExamineUtterances()[0].message(), "recovered");
}

TEST_F(TtsManagerTest, HandlesUnknownTxidReplyMidCall) {
  RecordingEventHandler speaker_handler;
  fidl::Client<fuchsia_accessibility_tts::Engine> speaker = OpenSpeaker(&speaker_handler);
  auto [engine_client_end, engine_server_end] =
      fidl::Endpoints<fuchsia_accessibility_tts::Engine>::Create();
  ASSERT_TRUE(tts_manager_->RegisterEngineForTesting(std::move(engine_client_end)).is_ok());
  RunLoopUntilIdle();

  bool enqueue_done = false;
  std::optional<fidl::Result<fuchsia_accessibility_tts::Engine::Enqueue>> enqueue_result;
  fuchsia_accessibility_tts::Utterance utterance;
  utterance.message("in flight");
  speaker->Enqueue({{.utterance = std::move(utterance)}})
      .Then([&enqueue_done, &enqueue_result](auto& result) {
        enqueue_done = true;
        enqueue_result = result;
      });

  bool speak_done = false;
  std::optional<fidl::Result<fuchsia_accessibility_tts::Engine::Speak>> speak_result;
  speaker->Speak().Then([&speak_done, &speak_result](auto& result) {
    speak_done = true;
    speak_result = result;
  });

  bool cancel_done = false;
  std::optional<fidl::Result<fuchsia_accessibility_tts::Engine::Cancel>> cancel_result;
  speaker->Cancel().Then([&cancel_done, &cancel_result](auto& result) {
    cancel_done = true;
    cancel_result = result;
  });

  RunLoopUntilIdle();
  EXPECT_FALSE(enqueue_done);
  EXPECT_FALSE(speak_done);
  EXPECT_FALSE(cancel_done);

  // Write a transactional reply header with a txid that does not match any pending transaction.
  fidl_message_header_t hdr;
  fidl_init_txn_header(&hdr, 0x12345678, 0, 0);
  ASSERT_EQ(engine_server_end.channel().write(0, &hdr, sizeof(hdr), nullptr, 0), ZX_OK);
  RunLoopUntilIdle();

  EXPECT_FALSE(speaker_handler.unbound);
  ASSERT_TRUE(enqueue_done);
  ASSERT_TRUE(enqueue_result.has_value());
  EXPECT_TRUE(IsDomainError(*enqueue_result, fuchsia_accessibility_tts::Error::kBadState));
  ASSERT_TRUE(speak_done);
  ASSERT_TRUE(speak_result.has_value());
  EXPECT_TRUE(IsDomainError(*speak_result, fuchsia_accessibility_tts::Error::kBadState));
  ASSERT_TRUE(cancel_done);
  ASSERT_TRUE(cancel_result.has_value());
  EXPECT_TRUE(cancel_result->is_ok());

  FakeEngine replacement_engine;
  EXPECT_TRUE(tts_manager_->RegisterEngineForTesting(replacement_engine.GetClientEnd(dispatcher()))
                  .is_ok());
  RunLoopUntilIdle();
  EXPECT_TRUE(EnqueueAndWait(speaker, "after protocol error").is_ok());
  ASSERT_EQ(replacement_engine.ExamineUtterances().size(), 1u);
  EXPECT_EQ(replacement_engine.ExamineUtterances()[0].message(), "after protocol error");
}

TEST_F(TtsManagerTest, HandlesTtsManagerResetMidCall) {
  RecordingEventHandler speaker_handler;
  fidl::Client<fuchsia_accessibility_tts::Engine> speaker = OpenSpeaker(&speaker_handler);
  FakeEngine fake_engine;
  fake_engine.SetDeferReplies(true);
  EXPECT_TRUE(
      tts_manager_->RegisterEngineForTesting(fake_engine.GetClientEnd(dispatcher())).is_ok());
  RunLoopUntilIdle();

  bool enqueue_done = false;
  std::optional<fidl::Result<fuchsia_accessibility_tts::Engine::Enqueue>> enqueue_result;
  fuchsia_accessibility_tts::Utterance utterance;
  utterance.message("in flight");
  speaker->Enqueue({{.utterance = std::move(utterance)}})
      .Then([&enqueue_done, &enqueue_result](auto& result) {
        enqueue_done = true;
        enqueue_result = result;
      });

  bool speak_done = false;
  std::optional<fidl::Result<fuchsia_accessibility_tts::Engine::Speak>> speak_result;
  speaker->Speak().Then([&speak_done, &speak_result](auto& result) {
    speak_done = true;
    speak_result = result;
  });

  bool cancel_done = false;
  std::optional<fidl::Result<fuchsia_accessibility_tts::Engine::Cancel>> cancel_result;
  speaker->Cancel().Then([&cancel_done, &cancel_result](auto& result) {
    cancel_done = true;
    cancel_result = result;
  });

  RunLoopUntilIdle();
  ASSERT_EQ(fake_engine.PendingEnqueueCount(), 1u);
  ASSERT_EQ(fake_engine.PendingSpeakCount(), 1u);
  ASSERT_EQ(fake_engine.PendingCancelCount(), 1u);

  tts_manager_.reset();
  RunLoopUntilIdle();

  EXPECT_TRUE(speaker_handler.unbound);
  ASSERT_TRUE(enqueue_done);
  ASSERT_TRUE(enqueue_result.has_value());
  EXPECT_TRUE(enqueue_result->is_error());
  ASSERT_TRUE(speak_done);
  ASSERT_TRUE(speak_result.has_value());
  EXPECT_TRUE(speak_result->is_error());
  ASSERT_TRUE(cancel_done);
  ASSERT_TRUE(cancel_result.has_value());
  EXPECT_TRUE(cancel_result->is_error());
}

TEST_F(TtsManagerTest, RegisterSpeakerThenEngine) {
  bool callback_invoked = false;
  tts_manager_->RegisterTTSEngineReadyCallback([&callback_invoked]() { callback_invoked = true; });

  // Register speaker.
  fidl::Client<fuchsia_accessibility_tts::Engine> speaker_1 = OpenSpeaker();
  RunLoopUntilIdle();

  // Callback should not have been invoked yet since no engine is registered
  // yet.
  EXPECT_FALSE(callback_invoked);

  // Register engine.
  FakeEngine fake_engine_1;
  EXPECT_TRUE(
      tts_manager_->RegisterEngineForTesting(fake_engine_1.GetClientEnd(dispatcher())).is_ok());
  RunLoopUntilIdle();

  // Callback should have been invoked now that both engine and speaker are
  // connected.
  EXPECT_TRUE(callback_invoked);
}

TEST_F(TtsManagerTest, RegisterEngineThenSpeaker) {
  bool callback_invoked = false;
  tts_manager_->RegisterTTSEngineReadyCallback([&callback_invoked]() { callback_invoked = true; });

  // Register engine.
  FakeEngine fake_engine_1;
  EXPECT_TRUE(
      tts_manager_->RegisterEngineForTesting(fake_engine_1.GetClientEnd(dispatcher())).is_ok());
  RunLoopUntilIdle();

  // Callback should not have been invoked yet since no speaker is registered
  // yet.
  EXPECT_FALSE(callback_invoked);

  // Register speaker.
  fidl::Client<fuchsia_accessibility_tts::Engine> speaker_1 = OpenSpeaker();
  RunLoopUntilIdle();

  // Callback should have been invoked now that both engine and speaker are
  // connected.
  EXPECT_TRUE(callback_invoked);
}

TEST_F(TtsManagerTest, ExposesFidlProtocolsViaComponentContext) {
  auto [manager_client_end, manager_server_end] =
      fidl::Endpoints<fuchsia_accessibility_tts::TtsManager>::Create();
  ASSERT_EQ(context_provider_.public_service_directory()->Connect(
                fidl::DiscoverableProtocolName<fuchsia_accessibility_tts::TtsManager>,
                manager_server_end.TakeChannel()),
            ZX_OK);
  fidl::Client<fuchsia_accessibility_tts::TtsManager> manager_client(std::move(manager_client_end),
                                                                     dispatcher());

  auto [registry_client_end, registry_server_end] =
      fidl::Endpoints<fuchsia_accessibility_tts::EngineRegistry>::Create();
  ASSERT_EQ(context_provider_.public_service_directory()->Connect(
                fidl::DiscoverableProtocolName<fuchsia_accessibility_tts::EngineRegistry>,
                registry_server_end.TakeChannel()),
            ZX_OK);
  fidl::Client<fuchsia_accessibility_tts::EngineRegistry> registry_client(
      std::move(registry_client_end), dispatcher());

  auto [speaker_client_end, speaker_server_end] =
      fidl::Endpoints<fuchsia_accessibility_tts::Engine>::Create();
  bool open_done = false;
  manager_client->OpenEngine({{.engine_request = std::move(speaker_server_end)}})
      .Then([&open_done](auto& result) {
        EXPECT_TRUE(result.is_ok());
        open_done = true;
      });

  FakeEngine fake_engine;
  bool register_done = false;
  registry_client->RegisterEngine({{.engine = fake_engine.GetClientEnd(dispatcher())}})
      .Then([&register_done](auto& result) {
        EXPECT_TRUE(result.is_ok());
        register_done = true;
      });

  RunLoopUntilIdle();
  EXPECT_TRUE(open_done);
  EXPECT_TRUE(register_done);

  fidl::Client<fuchsia_accessibility_tts::Engine> speaker(std::move(speaker_client_end),
                                                          dispatcher());
  EXPECT_TRUE(EnqueueAndWait(speaker, "via component context").is_ok());
  ASSERT_EQ(fake_engine.ExamineUtterances().size(), 1u);
  EXPECT_EQ(fake_engine.ExamineUtterances()[0].message(), "via component context");

  auto [dup_speaker_client_end, dup_speaker_server_end] =
      fidl::Endpoints<fuchsia_accessibility_tts::Engine>::Create();
  bool dup_open_done = false;
  manager_client->OpenEngine({{.engine_request = std::move(dup_speaker_server_end)}})
      .Then([&dup_open_done](auto& result) {
        EXPECT_TRUE(IsDomainError(result, fuchsia_accessibility_tts::Error::kBusy));
        dup_open_done = true;
      });

  FakeEngine duplicate_engine;
  bool dup_register_done = false;
  registry_client->RegisterEngine({{.engine = duplicate_engine.GetClientEnd(dispatcher())}})
      .Then([&dup_register_done](auto& result) {
        EXPECT_TRUE(IsDomainError(result, fuchsia_accessibility_tts::Error::kBusy));
        dup_register_done = true;
      });

  RunLoopUntilIdle();
  EXPECT_TRUE(dup_open_done);
  EXPECT_TRUE(dup_register_done);
}

}  // namespace
}  // namespace a11y
