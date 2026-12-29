// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/attachments/attachment_manager.h"

#include <lib/async/cpp/executor.h>
#include <lib/async/cpp/task.h>
#include <lib/fpromise/result.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/time.h>

#include <cstddef>
#include <memory>
#include <optional>
#include <string>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/feedback/attachments/types.h"
#include "src/developer/forensics/testing/gmatchers.h"
#include "src/developer/forensics/testing/gpretty_printers.h"  // IWYU pragma: keep
#include "src/developer/forensics/testing/unit_test_fixture.h"
#include "src/lib/timekeeper/async_test_clock.h"
#include "src/lib/timekeeper/test_clock.h"

namespace forensics::feedback {
namespace {

using ::testing::ElementsAre;
using ::testing::ElementsAreArray;
using ::testing::HasSubstr;
using ::testing::IsEmpty;
using ::testing::Pair;
using ::testing::UnorderedElementsAre;

class SimpleAttachmentProvider : public AttachmentProvider {
 public:
  SimpleAttachmentProvider(async_dispatcher_t* dispatcher, zx::duration delay,
                           std::map<AttachmentKey, std::string> data)
      : dispatcher_(dispatcher), delay_(delay), data_(std::move(data)), get_count_(0) {}

  SimpleAttachmentProvider(async_dispatcher_t* dispatcher, zx::duration delay, AttachmentKey key,
                           std::string data)
      : SimpleAttachmentProvider(dispatcher, delay, {{std::move(key), std::move(data)}}) {}

  AttachmentKeys GetKeys() const override {
    AttachmentKeys keys;
    for (const auto& [key, _] : data_) {
      keys.insert(key);
    }
    return keys;
  }

  ::fpromise::promise<AttachmentDataMap> Get(uint64_t ticket) override {
    ++get_count_;
    ::fpromise::bridge<AttachmentDataMap> bridge;
    completers_[ticket] = std::move(bridge.completer);

    async::PostDelayedTask(
        dispatcher_,
        [this, ticket] {
          if (completers_.contains(ticket)) {
            AttachmentDataMap result;
            for (const auto& [key, value] : data_) {
              result.emplace(key, AttachmentData(value));
            }
            completers_[ticket].complete_ok(std::move(result));
            completers_.erase(ticket);
          }
        },
        delay_);

    return bridge.consumer.promise_or(::fpromise::error());
  }

  void ForceCompletion(uint64_t ticket, Error error) override {
    ++force_completion_count_;
    if (completers_.contains(ticket)) {
      AttachmentDataMap result;
      for (const auto& [key, _] : data_) {
        result.emplace(key, AttachmentData(error));
      }
      completers_[ticket].complete_ok(std::move(result));
      completers_.erase(ticket);
    }
  }

  size_t GetCount() const { return get_count_; }
  size_t ForceCompletionCount() const { return force_completion_count_; }

 private:
  async_dispatcher_t* dispatcher_;

  zx::duration delay_;
  std::map<AttachmentKey, std::string> data_;
  size_t get_count_;
  size_t force_completion_count_{0};
  std::map<uint64_t, ::fpromise::completer<AttachmentDataMap>> completers_;
};

class AttachmentManagerTest : public UnitTestFixture {
 public:
  AttachmentManagerTest() : executor_(dispatcher()), clock_(dispatcher()) {}

 protected:
  Attachments Run(::fpromise::promise<Attachments> promise,
                  const std::optional<zx::duration> run_loop_for = std::nullopt) {
    Attachments attachments;
    bool completed = false;
    executor_.schedule_task(promise
                                .and_then([&attachments, &completed](Attachments& result) {
                                  attachments = std::move(result);
                                  completed = true;
                                })
                                .or_else([] { FX_LOGS(FATAL) << "Unreachable branch"; }));

    if (run_loop_for.has_value()) {
      RunLoopFor(*run_loop_for);
    } else {
      RunLoopUntilIdle();
    }

    FX_CHECK(completed);
    return attachments;
  }

  timekeeper::Clock* Clock() { return &clock_; }

 private:
  async::Executor executor_;
  timekeeper::AsyncTestClock clock_;
};

TEST_F(AttachmentManagerTest, Dynamic) {
  SimpleAttachmentProvider provider1(dispatcher(), zx::sec(1), "dynamic1", "value1");
  SimpleAttachmentProvider provider2(dispatcher(), zx::sec(3), "dynamic2", "value2");

  AttachmentManager manager(dispatcher(), Clock(), {"dynamic1", "dynamic2"},
                            {&provider1, &provider2});

  EXPECT_THAT(Run(manager.GetAttachments(zx::sec(1)), zx::sec(1)),
              ElementsAreArray({
                  Pair("dynamic1", AttachmentValueIs("value1")),
                  Pair("dynamic2", AttachmentValueIs(Error::kTimeout)),
              }));

  EXPECT_THAT(Run(manager.GetAttachments(zx::duration::infinite()), zx::sec(3)),
              ElementsAreArray({
                  Pair("dynamic1", AttachmentValueIs("value1")),
                  Pair("dynamic2", AttachmentValueIs("value2")),
              }));
}

TEST_F(AttachmentManagerTest, MultiKeyProvider) {
  SimpleAttachmentProvider single_provider(dispatcher(), zx::sec(1), "single", "single_value");
  SimpleAttachmentProvider multi_provider(dispatcher(), zx::sec(3),
                                          {
                                              {"multi1", "value1"},
                                              {"multi2", "value2"},
                                              {"empty", ""},
                                              {"dropped", "ignored"},
                                          });
  SimpleAttachmentProvider unallowlisted_provider(dispatcher(), zx::sec(1), "unlisted", "unused");

  AttachmentManager manager(dispatcher(), Clock(), {"single", "multi1", "multi2", "empty"},
                            {&single_provider, &multi_provider, &unallowlisted_provider});

  EXPECT_THAT(Run(manager.GetAttachments(zx::duration::infinite()), zx::sec(3)),
              UnorderedElementsAre(Pair("single", AttachmentValueIs("single_value")),
                                   Pair("multi1", AttachmentValueIs("value1")),
                                   Pair("multi2", AttachmentValueIs("value2")),
                                   Pair("empty", AttachmentValueIs(Error::kMissingValue))));
  EXPECT_EQ(multi_provider.GetCount(), 1u);
  EXPECT_EQ(unallowlisted_provider.GetCount(), 0u);
}

TEST_F(AttachmentManagerTest, MultiKeyProviderTimeout) {
  SimpleAttachmentProvider single_provider(dispatcher(), zx::sec(1), "single", "single_value");
  SimpleAttachmentProvider multi_provider(dispatcher(), zx::sec(3),
                                          {
                                              {"multi1", "value1"},
                                              {"multi2", "value2"},
                                              {"dropped", "ignored"},
                                          });

  AttachmentManager manager(dispatcher(), Clock(), {"single", "multi1", "multi2"},
                            {&single_provider, &multi_provider});

  EXPECT_THAT(Run(manager.GetAttachments(zx::sec(1)), zx::sec(1)),
              UnorderedElementsAre(Pair("single", AttachmentValueIs("single_value")),
                                   Pair("multi1", AttachmentValueIs(Error::kTimeout)),
                                   Pair("multi2", AttachmentValueIs(Error::kTimeout))));
}

TEST_F(AttachmentManagerTest, CollectionDuration) {
  timekeeper::TestClock clock;

  SimpleAttachmentProvider provider(dispatcher(), zx::sec(5),
                                    {{"key1", "value1"}, {"key2", "value2"}});
  AttachmentManager manager(dispatcher(), &clock, {"key1", "key2"}, {&provider});

  ::fpromise::promise<Attachments> promise = manager.GetAttachments(zx::duration::infinite());
  clock.SetMonotonic(zx::time_monotonic(0) + zx::sec(5));
  const Attachments attachments = Run(std::move(promise), zx::sec(5));

  EXPECT_THAT(attachments, ElementsAre(Pair("key1", AttachmentValueIs("value1")),
                                       Pair("key2", AttachmentValueIs("value2"))));
  EXPECT_EQ(attachments.at("key1").CollectionDuration(), zx::sec(5));
  EXPECT_EQ(attachments.at("key2").CollectionDuration(), zx::sec(5));
}

TEST_F(AttachmentManagerTest, NoProvider) {
  ASSERT_DEATH(
      { AttachmentManager manager(dispatcher(), Clock(), {"unknown.attachment"}); },
      HasSubstr("Attachment \"unknown.attachment\" collected by 0 providers"));
}

TEST_F(AttachmentManagerTest, DuplicateProviderKey) {
  SimpleAttachmentProvider provider1(dispatcher(), zx::sec(1),
                                     {{"shared", "value1"}, {"only1", "value1"}});
  SimpleAttachmentProvider provider2(dispatcher(), zx::sec(1), "shared", "value2");

  ASSERT_DEATH(
      {
        AttachmentManager manager(dispatcher(), Clock(), {"shared", "only1"},
                                  {&provider1, &provider2});
      },
      HasSubstr("Attachment \"shared\" collected by 2 providers"));
}

class PartialOrErrorProvider : public AttachmentProvider {
 public:
  PartialOrErrorProvider(AttachmentKeys keys,
                         std::optional<std::map<AttachmentKey, std::string>> returned)
      : keys_(std::move(keys)), returned_(std::move(returned)) {}

  AttachmentKeys GetKeys() const override { return keys_; }

  ::fpromise::promise<AttachmentDataMap> Get(uint64_t ticket) override {
    if (!returned_.has_value()) {
      return ::fpromise::make_result_promise<AttachmentDataMap>(::fpromise::error());
    }

    AttachmentDataMap result;
    for (const auto& [key, value] : *returned_) {
      result.emplace(key, AttachmentData(value));
    }
    return ::fpromise::make_ok_promise(std::move(result));
  }

  void ForceCompletion(uint64_t ticket, Error error) override {}

 private:
  AttachmentKeys keys_;
  std::optional<std::map<AttachmentKey, std::string>> returned_;
};

TEST_F(AttachmentManagerTest, MissingAndUndeclaredKeysFromProvider) {
  // Declares "present" and "missing", omits "missing", and returns an undeclared key "other" owned
  // by |other_provider|.
  PartialOrErrorProvider partial_provider(
      {"present", "missing"},
      std::map<AttachmentKey, std::string>{{"present", "value1"}, {"other", "wrong"}});
  SimpleAttachmentProvider other_provider(dispatcher(), zx::sec(0), "other", "value2");

  AttachmentManager manager(dispatcher(), Clock(), {"present", "missing", "other"},
                            {&partial_provider, &other_provider});

  EXPECT_THAT(Run(manager.GetAttachments(zx::duration::infinite())),
              UnorderedElementsAre(Pair("present", AttachmentValueIs("value1")),
                                   Pair("missing", AttachmentValueIs(Error::kLogicError)),
                                   Pair("other", AttachmentValueIs("value2"))));
}

TEST_F(AttachmentManagerTest, ProviderPromiseErrorReturnsLogicError) {
  PartialOrErrorProvider error_provider({"key1", "key2"}, /*returned=*/std::nullopt);
  AttachmentManager manager(dispatcher(), Clock(), {"key1", "key2"}, {&error_provider});

  EXPECT_THAT(Run(manager.GetAttachments(zx::duration::infinite())),
              UnorderedElementsAre(Pair("key1", AttachmentValueIs(Error::kLogicError)),
                                   Pair("key2", AttachmentValueIs(Error::kLogicError))));
}

class OrderRecordingProvider : public AttachmentProvider {
 public:
  OrderRecordingProvider(AttachmentKey key, std::vector<std::string>* call_order)
      : key_(std::move(key)), call_order_(call_order) {}

  AttachmentKeys GetKeys() const override { return {key_}; }

  ::fpromise::promise<AttachmentDataMap> Get(uint64_t ticket) override {
    call_order_->push_back(key_);
    return ::fpromise::make_ok_promise(MakeAttachmentDataMap(key_, AttachmentData("value")));
  }

  void ForceCompletion(uint64_t ticket, Error error) override {}

 private:
  AttachmentKey key_;
  std::vector<std::string>* call_order_;
};

TEST_F(AttachmentManagerTest, CallsProvidersInOrder) {
  std::vector<std::string> call_order;
  OrderRecordingProvider first("first", &call_order);
  OrderRecordingProvider second("second", &call_order);
  OrderRecordingProvider third("third", &call_order);

  AttachmentManager manager(dispatcher(), Clock(), {"first", "second", "third"},
                            {&third, &first, &second});

  EXPECT_THAT(Run(manager.GetAttachments(zx::duration::infinite())),
              UnorderedElementsAre(Pair("first", AttachmentValueIs("value")),
                                   Pair("second", AttachmentValueIs("value")),
                                   Pair("third", AttachmentValueIs("value"))));
  EXPECT_THAT(call_order, ElementsAre("third", "first", "second"));
}

TEST_F(AttachmentManagerTest, OptInProviderSkippedUnlessRequested) {
  SimpleAttachmentProvider default_provider(dispatcher(), zx::sec(1), "default", "val1");
  SimpleAttachmentProvider opt_in_provider(dispatcher(), zx::sec(1), "opt_in", "val2");

  AttachmentManager manager(dispatcher(), Clock(), {"default"}, {&default_provider},
                            {&opt_in_provider});

  EXPECT_THAT(Run(manager.GetAttachments(zx::duration::infinite()), zx::sec(1)),
              UnorderedElementsAre(Pair("default", AttachmentValueIs("val1"))));
  EXPECT_EQ(opt_in_provider.GetCount(), 0u);

  EXPECT_THAT(Run(manager.GetAttachments(zx::duration::infinite(), {"opt_in"}), zx::sec(1)),
              UnorderedElementsAre(Pair("default", AttachmentValueIs("val1")),
                                   Pair("opt_in", AttachmentValueIs("val2"))));
  EXPECT_EQ(opt_in_provider.GetCount(), 1u);
}

TEST_F(AttachmentManagerTest, OptInProviderTimesOut) {
  SimpleAttachmentProvider default_provider(dispatcher(), zx::sec(1), "default", "val1");
  SimpleAttachmentProvider opt_in_provider(dispatcher(), zx::sec(3), "opt_in", "val2");

  AttachmentManager manager(dispatcher(), Clock(), {"default"}, {&default_provider},
                            {&opt_in_provider});

  EXPECT_THAT(Run(manager.GetAttachments(zx::sec(1), {"opt_in"}), zx::sec(1)),
              UnorderedElementsAre(Pair("default", AttachmentValueIs("val1")),
                                   Pair("opt_in", AttachmentValueIs(Error::kTimeout))));
}

TEST_F(AttachmentManagerTest, UnrequestedOptInProviderNotForcedOnTimeout) {
  SimpleAttachmentProvider default_provider(dispatcher(), zx::sec(3), "default", "val1");
  SimpleAttachmentProvider opt_in_provider(dispatcher(), zx::sec(3), "opt_in", "val2");

  AttachmentManager manager(dispatcher(), Clock(), {"default"}, {&default_provider},
                            {&opt_in_provider});

  EXPECT_THAT(Run(manager.GetAttachments(zx::sec(1)), zx::sec(1)),
              UnorderedElementsAre(Pair("default", AttachmentValueIs(Error::kTimeout))));
  EXPECT_EQ(opt_in_provider.GetCount(), 0u);
  EXPECT_EQ(opt_in_provider.ForceCompletionCount(), 0u);
}

TEST_F(AttachmentManagerTest, UnregisteredOptInKeyReturnsLogicError) {
  SimpleAttachmentProvider default_provider(dispatcher(), zx::sec(0), "default", "val1");

  AttachmentManager manager(dispatcher(), Clock(), {"default"}, {&default_provider});

  EXPECT_THAT(Run(manager.GetAttachments(zx::duration::infinite(), {"unknown"})),
              UnorderedElementsAre(Pair("default", AttachmentValueIs("val1")),
                                   Pair("unknown", AttachmentValueIs(Error::kLogicError))));
}

TEST_F(AttachmentManagerTest, AllowlistedOptInKeyIsCollectedOnce) {
  SimpleAttachmentProvider default_provider(dispatcher(), zx::sec(0), "default", "val1");

  AttachmentManager manager(dispatcher(), Clock(), {"default"}, {&default_provider});

  EXPECT_THAT(Run(manager.GetAttachments(zx::duration::infinite(), {"default"})),
              UnorderedElementsAre(Pair("default", AttachmentValueIs("val1"))));
  EXPECT_EQ(default_provider.GetCount(), 1u);
}

TEST_F(AttachmentManagerTest, PatternMatchesZeroKeys) {
  SimpleAttachmentProvider provider(dispatcher(), zx::sec(0),
                                    {
                                        {"exact.txt", "exact_value"},
                                        {"unmatched.txt", "ignored"},
                                    });

  AttachmentManager unmatched_only(
      dispatcher(), Clock(), {"log.system.previous_boot_*.txt", "annotations.previous_boot*.json"},
      {&provider});
  EXPECT_THAT(unmatched_only.Allowlist(), IsEmpty());
  EXPECT_THAT(Run(unmatched_only.GetAttachments(zx::duration::infinite())), IsEmpty());
  EXPECT_EQ(provider.GetCount(), 0u);

  AttachmentManager mixed(
      dispatcher(), Clock(),
      {"exact.txt", "log.system.previous_boot_*.txt", "annotations.previous_boot*.json"},
      {&provider});
  EXPECT_THAT(mixed.Allowlist(), UnorderedElementsAre("exact.txt"));
  EXPECT_THAT(Run(mixed.GetAttachments(zx::duration::infinite())),
              UnorderedElementsAre(Pair("exact.txt", AttachmentValueIs("exact_value"))));
  EXPECT_EQ(provider.GetCount(), 1u);
}

TEST_F(AttachmentManagerTest, PatternMatchesSingleAndMultipleKeysAcrossProviders) {
  SimpleAttachmentProvider provider1(dispatcher(), zx::sec(0),
                                     {
                                         {"log.system.previous_boot.txt", "boot1"},
                                         {"log.system.previous_boot_2.txt", "boot2"},
                                         {"log.system.previous_boot_10.txt", "boot10"},
                                         {"annotations.previous_boot.json", "ann1"},
                                         {"annotations.previous_boot_2.json", "ann2"},
                                         {"annotations.previous_boot_10.json", "ann10"},
                                         {"logXsystem.previous_boot_2.txt", "dot_mismatch"},
                                         {"annotations.json", "not_previous_boot"},
                                     });
  SimpleAttachmentProvider provider2(dispatcher(), zx::sec(0),
                                     {
                                         {"log.system.previous_boot_extra.txt", "extra"},
                                         {"literal[0].txt", "bracket"},
                                         {"literal0.txt", "no_bracket"},
                                     });

  AttachmentManager manager(dispatcher(), Clock(),
                            {
                                "log.system.previous_boot.txt",
                                "log.system.previous_boot_*.txt",
                                "annotations.previous_boot*.json",
                                "literal[0].*",
                            },
                            {&provider1, &provider2});

  EXPECT_THAT(
      manager.Allowlist(),
      UnorderedElementsAre("log.system.previous_boot.txt", "log.system.previous_boot_2.txt",
                           "log.system.previous_boot_10.txt", "log.system.previous_boot_extra.txt",
                           "annotations.previous_boot.json", "annotations.previous_boot_2.json",
                           "annotations.previous_boot_10.json", "literal[0].txt"));

  EXPECT_THAT(
      Run(manager.GetAttachments(zx::duration::infinite())),
      UnorderedElementsAre(Pair("log.system.previous_boot.txt", AttachmentValueIs("boot1")),
                           Pair("log.system.previous_boot_2.txt", AttachmentValueIs("boot2")),
                           Pair("log.system.previous_boot_10.txt", AttachmentValueIs("boot10")),
                           Pair("log.system.previous_boot_extra.txt", AttachmentValueIs("extra")),
                           Pair("annotations.previous_boot.json", AttachmentValueIs("ann1")),
                           Pair("annotations.previous_boot_2.json", AttachmentValueIs("ann2")),
                           Pair("annotations.previous_boot_10.json", AttachmentValueIs("ann10")),
                           Pair("literal[0].txt", AttachmentValueIs("bracket"))));
}

TEST_F(AttachmentManagerTest, MultipleWildcardsAndBoundaryMatching) {
  SimpleAttachmentProvider provider(dispatcher(), zx::sec(0),
                                    {
                                        {"abc", "v1"},
                                        {"axbxbxc", "v2"},
                                        {"ab", "drop1"},
                                        {"ac", "drop2"},
                                        {"aba", "drop3"},
                                        {"ababa", "drop4"},
                                        {"abaaba", "v3"},
                                        {"abaXaba", "v4"},
                                        {"foo.bar", "v5"},
                                    });

  AttachmentManager manager(dispatcher(), Clock(), {"a*b*c", "aba*aba", "foo**bar"}, {&provider});

  EXPECT_THAT(manager.Allowlist(),
              UnorderedElementsAre("abc", "axbxbxc", "abaaba", "abaXaba", "foo.bar"));
  EXPECT_THAT(Run(manager.GetAttachments(zx::duration::infinite())),
              UnorderedElementsAre(
                  Pair("abc", AttachmentValueIs("v1")), Pair("axbxbxc", AttachmentValueIs("v2")),
                  Pair("abaaba", AttachmentValueIs("v3")), Pair("abaXaba", AttachmentValueIs("v4")),
                  Pair("foo.bar", AttachmentValueIs("v5"))));
}

TEST_F(AttachmentManagerTest, QuestionMarkMatchesLiterally) {
  SimpleAttachmentProvider provider(dispatcher(), zx::sec(0),
                                    {
                                        {"slot_?.bin", "exact_question"},
                                        {"slot_a.bin", "letter_a"},
                                        {"pref_?.txt", "pattern_question"},
                                        {"pref_a.txt", "pattern_letter"},
                                    });

  AttachmentManager manager(dispatcher(), Clock(), {"slot_?.bin", "pref_?.*"}, {&provider});

  EXPECT_THAT(manager.Allowlist(), UnorderedElementsAre("slot_?.bin", "pref_?.txt"));
  EXPECT_THAT(Run(manager.GetAttachments(zx::duration::infinite())),
              UnorderedElementsAre(Pair("slot_?.bin", AttachmentValueIs("exact_question")),
                                   Pair("pref_?.txt", AttachmentValueIs("pattern_question"))));
}

TEST_F(AttachmentManagerTest, QuestionMarkEntryRequiresExactProvider) {
  SimpleAttachmentProvider provider(dispatcher(), zx::sec(0), "slot_a.bin", "value");

  ASSERT_DEATH(
      { AttachmentManager manager(dispatcher(), Clock(), {"slot_?.bin"}, {&provider}); },
      HasSubstr("Attachment \"slot_?.bin\" collected by 0 providers"));
}

TEST_F(AttachmentManagerTest, OverlappingExactAndPatternEntries) {
  SimpleAttachmentProvider provider(dispatcher(), zx::sec(0),
                                    {
                                        {"log.a.txt", "exact_and_patterns"},
                                        {"log.b.txt", "overlapping_patterns"},
                                        {"other.txt", "leading_star"},
                                        {"other.bin", "unmatched"},
                                    });

  AttachmentManager manager(dispatcher(), Clock(), {"log.a.txt", "log.*.txt", "*.txt"},
                            {&provider});

  EXPECT_THAT(manager.Allowlist(), UnorderedElementsAre("log.a.txt", "log.b.txt", "other.txt"));
  EXPECT_THAT(Run(manager.GetAttachments(zx::duration::infinite())),
              UnorderedElementsAre(Pair("log.a.txt", AttachmentValueIs("exact_and_patterns")),
                                   Pair("log.b.txt", AttachmentValueIs("overlapping_patterns")),
                                   Pair("other.txt", AttachmentValueIs("leading_star"))));
  EXPECT_EQ(provider.GetCount(), 1u);
}

TEST_F(AttachmentManagerTest, ExactEntryStillRequiresProviderWhenPatternsPresent) {
  SimpleAttachmentProvider provider(dispatcher(), zx::sec(0), "present.1", "value");

  ASSERT_DEATH(
      {
        AttachmentManager manager(dispatcher(), Clock(), {"missing.exact", "present.*"},
                                  {&provider});
      },
      HasSubstr("Attachment \"missing.exact\" collected by 0 providers"));
}

TEST_F(AttachmentManagerTest, DuplicateProviderKeyMatchedByPattern) {
  SimpleAttachmentProvider provider1(dispatcher(), zx::sec(0),
                                     {{"log.a", "value1"}, {"log.shared", "value1"}});
  SimpleAttachmentProvider provider2(dispatcher(), zx::sec(0),
                                     {{"log.b", "value2"}, {"log.shared", "value2"}});

  ASSERT_DEATH(
      { AttachmentManager manager(dispatcher(), Clock(), {"log.*"}, {&provider1, &provider2}); },
      HasSubstr("Attachment \"log.shared\" collected by 2 providers"));
}

TEST_F(AttachmentManagerTest, OptInKeyCollidingWithExactAllowlist) {
  SimpleAttachmentProvider default_provider(dispatcher(), zx::sec(0), "shared", "val1");
  SimpleAttachmentProvider opt_in_provider(dispatcher(), zx::sec(0), "shared", "val2");

  ASSERT_DEATH(
      {
        AttachmentManager manager(dispatcher(), Clock(), {"shared"}, {&default_provider},
                                  {&opt_in_provider});
      },
      HasSubstr("Opt-in attachment \"shared\" also in allowlist"));
}

TEST_F(AttachmentManagerTest, OptInKeyCollidingWithAllowlistPattern) {
  SimpleAttachmentProvider opt_in_provider(dispatcher(), zx::sec(0), "starnix_zxdump.zst", "dump");

  ASSERT_DEATH(
      {
        AttachmentManager manager(dispatcher(), Clock(), {"starnix_*.zst"}, {}, {&opt_in_provider});
      },
      HasSubstr("Opt-in attachment \"starnix_zxdump.zst\" also in allowlist"));
}

TEST_F(AttachmentManagerTest, PatternAllowlistedOptInKeyIsCollectedOnce) {
  SimpleAttachmentProvider default_provider(dispatcher(), zx::sec(0), "log.1", "val1");

  AttachmentManager manager(dispatcher(), Clock(), {"log.*"}, {&default_provider});

  EXPECT_THAT(Run(manager.GetAttachments(zx::duration::infinite(), {"log.1"})),
              UnorderedElementsAre(Pair("log.1", AttachmentValueIs("val1"))));
  EXPECT_EQ(default_provider.GetCount(), 1u);
}

}  // namespace
}  // namespace forensics::feedback
