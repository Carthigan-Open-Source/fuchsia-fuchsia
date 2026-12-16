// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_MEDIA_CODEC_FACTORY_CODEC_ISOLATE_H_
#define SRC_MEDIA_CODEC_FACTORY_CODEC_ISOLATE_H_

#include <fuchsia/mediacodec/cpp/fidl.h>
#include <lib/fidl/cpp/binding.h>
#include <lib/sys/cpp/component_context.h>

#include <string>
#include <string_view>
#include <vector>

inline constexpr std::string_view kIsolateRelativeUrlSbc = "#meta/codec_runner_sw_sbc.cm";
inline constexpr std::string_view kIsolateRelativeUrlAac = "#meta/codec_runner_sw_aac.cm";
inline constexpr std::string_view kIsolateRelativeUrlCvsd = "#meta/codec_runner_sw_cvsd.cm";
inline constexpr std::string_view kIsolateRelativeUrlFfmpeg = "#meta/codec_runner_sw_ffmpeg.cm";
inline constexpr std::string_view kIsolateRelativeUrlLc3 = "#meta/codec_runner_sw_lc3.cm";

enum class IsolateType {
  kSw,
  kMagma,
};

bool IsAllowedIsolateUrl(std::string_view component_url, IsolateType type,
                         const std::vector<std::string>& allowed_magma_urls);

void ForwardToIsolate(std::string component_url, IsolateType type,
                      sys::ComponentContext* component_context,
                      const std::vector<std::string>& allowed_magma_urls,
                      fit::function<void(fuchsia::mediacodec::CodecFactoryPtr)> connect_func,
                      fit::function<void(void)> failure_func);

#endif  // SRC_MEDIA_CODEC_FACTORY_CODEC_ISOLATE_H_
