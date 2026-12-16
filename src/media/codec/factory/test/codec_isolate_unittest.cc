// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/media/codec/factory/codec_isolate.h"

#include <string>
#include <vector>

#include <gtest/gtest.h>

namespace {

TEST(CodecIsolateTest, IsAllowedIsolateUrlMagmaEmptyAllowlist) {
  const std::vector<std::string> empty_allowlist;
  EXPECT_FALSE(IsAllowedIsolateUrl("", IsolateType::kMagma, empty_allowlist));
  EXPECT_FALSE(
      IsAllowedIsolateUrl("#meta/fake_codec_factory.cm", IsolateType::kMagma, empty_allowlist));
  EXPECT_FALSE(IsAllowedIsolateUrl("fuchsia-pkg://fuchsia.com/pkg#meta/comp.cm",
                                   IsolateType::kMagma, empty_allowlist));
}

TEST(CodecIsolateTest, IsAllowedIsolateUrlMagmaExactMatchAndRejections) {
  const std::vector<std::string> allowlist = {
      "#meta/fake_codec_factory.cm",
      "fuchsia-pkg://fuchsia.com/valid_pkg#meta/valid_codec.cm",
  };

  EXPECT_TRUE(IsAllowedIsolateUrl("#meta/fake_codec_factory.cm", IsolateType::kMagma, allowlist));
  EXPECT_TRUE(IsAllowedIsolateUrl("fuchsia-pkg://fuchsia.com/valid_pkg#meta/valid_codec.cm",
                                  IsolateType::kMagma, allowlist));

  // Hostile / non-allowlisted URLs.
  EXPECT_FALSE(
      IsAllowedIsolateUrl("fuchsia-pkg://fuchsia.com/some-base-pkg#meta/unrelated_component.cm",
                          IsolateType::kMagma, allowlist));
  EXPECT_FALSE(IsAllowedIsolateUrl("#meta/codec_factory.cm", IsolateType::kMagma, allowlist));
  EXPECT_FALSE(
      IsAllowedIsolateUrl("#meta/codec_runner_sw_ffmpeg.cm", IsolateType::kMagma, allowlist));
  EXPECT_FALSE(IsAllowedIsolateUrl("#meta/../../../etc", IsolateType::kMagma, allowlist));
  EXPECT_FALSE(IsAllowedIsolateUrl("cast:00000000", IsolateType::kMagma, allowlist));

  // Prefix/suffix/query/fragment/whitespace bypass attempts.
  EXPECT_FALSE(
      IsAllowedIsolateUrl("#meta/fake_codec_factory.cm?foo", IsolateType::kMagma, allowlist));
  EXPECT_FALSE(
      IsAllowedIsolateUrl("#meta/fake_codec_factory.cm#bar", IsolateType::kMagma, allowlist));
  EXPECT_FALSE(IsAllowedIsolateUrl("#meta/fake_codec_factory.cm ", IsolateType::kMagma, allowlist));
  EXPECT_FALSE(IsAllowedIsolateUrl("", IsolateType::kMagma, allowlist));

  // Embedded NUL byte.
  using namespace std::string_literals;
  const std::string embedded_nul = "#meta/fake_codec_factory.cm\0x"s;
  EXPECT_FALSE(IsAllowedIsolateUrl(embedded_nul, IsolateType::kMagma, allowlist));
  EXPECT_FALSE(IsAllowedIsolateUrl(embedded_nul, IsolateType::kMagma, {embedded_nul}));

  // Misconfigured empty string in allowlist must still reject empty URLs.
  const std::vector<std::string> allowlist_with_empty = {""};
  EXPECT_FALSE(IsAllowedIsolateUrl("", IsolateType::kMagma, allowlist_with_empty));
}

TEST(CodecIsolateTest, IsAllowedIsolateUrlSw) {
  const std::vector<std::string> empty_allowlist;
  EXPECT_TRUE(IsAllowedIsolateUrl(kIsolateRelativeUrlSbc, IsolateType::kSw, empty_allowlist));
  EXPECT_TRUE(IsAllowedIsolateUrl(kIsolateRelativeUrlAac, IsolateType::kSw, empty_allowlist));
  EXPECT_TRUE(IsAllowedIsolateUrl(kIsolateRelativeUrlCvsd, IsolateType::kSw, empty_allowlist));
  EXPECT_TRUE(IsAllowedIsolateUrl(kIsolateRelativeUrlFfmpeg, IsolateType::kSw, empty_allowlist));
  EXPECT_TRUE(IsAllowedIsolateUrl(kIsolateRelativeUrlLc3, IsolateType::kSw, empty_allowlist));

  EXPECT_FALSE(IsAllowedIsolateUrl("", IsolateType::kSw, empty_allowlist));
  EXPECT_FALSE(
      IsAllowedIsolateUrl("#meta/fake_codec_factory.cm", IsolateType::kSw, empty_allowlist));
  EXPECT_FALSE(IsAllowedIsolateUrl("#meta/codec_factory.cm", IsolateType::kSw, empty_allowlist));
  EXPECT_FALSE(IsAllowedIsolateUrl("fuchsia-pkg://fuchsia.com/pkg#meta/codec_runner_sw_ffmpeg.cm",
                                   IsolateType::kSw, empty_allowlist));
}

TEST(CodecIsolateTest, IsAllowedIsolateUrlInvalidType) {
  const std::vector<std::string> allowlist = {"#meta/fake_codec_factory.cm"};
  auto invalid_type = static_cast<IsolateType>(99);
  EXPECT_FALSE(IsAllowedIsolateUrl("#meta/fake_codec_factory.cm", invalid_type, allowlist));
  EXPECT_FALSE(IsAllowedIsolateUrl(kIsolateRelativeUrlFfmpeg, invalid_type, allowlist));
}

TEST(CodecIsolateTest, ForwardToIsolateRejectsDisallowedBeforeRealmConnect) {
  const std::vector<std::string> allowlist = {"#meta/fake_codec_factory.cm"};

  auto expect_rejected = [&](std::string url, IsolateType type) {
    bool connected = false;
    bool failed = false;
    // Passing nullptr for ComponentContext proves ForwardToIsolate rejects
    // before touching ComponentContext::svc() or fuchsia.component.Realm.
    ForwardToIsolate(
        std::move(url), type, nullptr, allowlist,
        [&](fuchsia::mediacodec::CodecFactoryPtr) { connected = true; }, [&]() { failed = true; });
    EXPECT_FALSE(connected);
    EXPECT_TRUE(failed);
  };

  expect_rejected("fuchsia-pkg://fuchsia.com/some-base-pkg#meta/unrelated.cm", IsolateType::kMagma);
  expect_rejected("#meta/codec_factory.cm", IsolateType::kMagma);
  expect_rejected("#meta/../../../etc", IsolateType::kMagma);
  expect_rejected("cast:00000000", IsolateType::kMagma);
  expect_rejected("", IsolateType::kMagma);
  expect_rejected("#meta/fake_codec_factory.cm", IsolateType::kSw);
  expect_rejected("#meta/fake_codec_factory.cm", static_cast<IsolateType>(99));
}

}  // namespace
