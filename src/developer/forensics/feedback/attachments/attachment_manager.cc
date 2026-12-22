// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/attachments/attachment_manager.h"

#include <lib/async/cpp/task.h>
#include <lib/fpromise/promise.h>
#include <lib/syslog/cpp/macros.h>

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <map>
#include <set>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include "src/developer/forensics/feedback/attachments/types.h"

namespace forensics::feedback {
namespace {

bool IsPattern(const std::string_view entry) { return entry.contains('*'); }

// Matches |key| against |pattern| where '*' matches zero or more characters and all other
// characters (including '.' and '?') are matched literally.
bool MatchesPattern(std::string_view pattern, std::string_view key) {
  const size_t first_star = pattern.find('*');
  if (first_star == std::string_view::npos) {
    return pattern == key;
  }

  const std::string_view prefix = pattern.substr(0, first_star);
  if (!key.starts_with(prefix)) {
    return false;
  }
  key.remove_prefix(prefix.size());
  pattern.remove_prefix(first_star + 1);

  while (true) {
    const size_t next_star = pattern.find('*');
    if (next_star == std::string_view::npos) {
      return key.ends_with(pattern);
    }

    const std::string_view segment = pattern.substr(0, next_star);
    const size_t match_pos = key.find(segment);
    if (match_pos == std::string_view::npos) {
      return false;
    }
    key.remove_prefix(match_pos + segment.size());
    pattern.remove_prefix(next_star + 1);
  }
}

AttachmentKeys FilterKeys(const AttachmentKeys& requested, const AttachmentKeys& available) {
  AttachmentKeys matched;
  for (const AttachmentKey& key : available) {
    if (requested.contains(key)) {
      matched.insert(key);
    }
  }
  return matched;
}

}  // namespace

AttachmentManager::AttachmentManager(async_dispatcher_t* dispatcher, timekeeper::Clock* clock,
                                     const std::set<std::string>& allowlist,
                                     const std::vector<AttachmentProvider*>& providers,
                                     const std::vector<AttachmentProvider*>& opt_in_providers)
    : dispatcher_(dispatcher), clock_(clock) {
  std::set<std::string_view> exact_entries;
  std::vector<std::string_view> patterns;
  for (const std::string& entry : allowlist) {
    if (IsPattern(entry)) {
      patterns.push_back(entry);
    } else {
      exact_entries.insert(entry);
    }
  }

  auto matches_allowlist = [&](const std::string_view key) {
    return exact_entries.contains(key) ||
           std::ranges::any_of(patterns, [key](const std::string_view pattern) {
             return MatchesPattern(pattern, key);
           });
  };

  std::map<AttachmentKey, size_t, std::less<>> provider_counts;
  for (AttachmentProvider* provider : providers) {
    FX_CHECK(provider != nullptr);
    AttachmentKeys allowed_keys;
    for (const AttachmentKey& key : provider->GetKeys()) {
      if (matches_allowlist(key)) {
        allowed_keys.insert(key);
        ++provider_counts[key];
        allowlist_.insert(key);
      } else {
        FX_LOGS(INFO) << "Attachment \"" << key << "\" not allowlisted, dropping";
      }
    }

    if (!allowed_keys.empty()) {
      providers_.push_back(ActiveProvider{
          .keys = std::move(allowed_keys),
          .provider = provider,
      });
    }
  }

  for (const std::string_view entry : exact_entries) {
    const auto it = provider_counts.find(entry);
    const size_t num_providers = it != provider_counts.end() ? it->second : 0;
    FX_CHECK(num_providers == 1) << "Attachment \"" << entry << "\" collected by " << num_providers
                                 << " providers";
  }

  for (const auto& [key, num_providers] : provider_counts) {
    FX_CHECK(num_providers == 1) << "Attachment \"" << key << "\" collected by " << num_providers
                                 << " providers";
  }

  AttachmentKeys seen_opt_in_keys;
  for (AttachmentProvider* provider : opt_in_providers) {
    FX_CHECK(provider != nullptr);
    AttachmentKeys keys = provider->GetKeys();
    for (const AttachmentKey& key : keys) {
      FX_CHECK(!matches_allowlist(key)) << "Opt-in attachment \"" << key << "\" also in allowlist";
      FX_CHECK(seen_opt_in_keys.insert(key).second)
          << "Opt-in attachment \"" << key << "\" registered by multiple providers";
    }

    if (!keys.empty()) {
      opt_in_providers_.push_back(ActiveProvider{
          .keys = std::move(keys),
          .provider = provider,
      });
    }
  }
}

::fpromise::promise<Attachments> AttachmentManager::GetAttachments(
    const zx::duration timeout, const AttachmentKeys& opt_in_keys) {
  std::vector<::fpromise::promise<Attachments>> promises;
  std::vector<AttachmentProvider*> started_providers;

  const uint64_t ticket = ++next_ticket_;
  auto collect_from = [&](AttachmentProvider* provider, AttachmentKeys allowed_keys) {
    started_providers.push_back(provider);
    const zx::time_monotonic start = clock_->MonotonicNow();
    promises.push_back(provider->Get(ticket).then(
        [clock = clock_, start, allowed_keys = std::move(allowed_keys)](
            ::fpromise::result<AttachmentDataMap>& result) -> ::fpromise::result<Attachments> {
          const zx::time_monotonic end = clock->MonotonicNow();
          const zx::duration duration = end - start;

          Attachments collected;
          if (!result.is_ok()) {
            FX_LOGS(WARNING) << "Attachment provider returned an error";
            for (const AttachmentKey& key : allowed_keys) {
              collected.emplace(key, AttachmentValue(Error::kLogicError, duration));
            }
            return ::fpromise::ok(std::move(collected));
          }

          AttachmentDataMap data_map = result.take_value();
          for (const AttachmentKey& key : allowed_keys) {
            if (!data_map.contains(key)) {
              FX_LOGS(WARNING) << "Attachment \"" << key << "\" missing from provider result";
              collected.emplace(key, AttachmentValue(Error::kLogicError, duration));
              continue;
            }

            AttachmentData data = std::move(data_map.at(key));
            // Consider any attachments without content as missing attachments.
            if (data.HasValue() && data.Value().empty()) {
              data = AttachmentData(data.HasError() ? data.Error() : Error::kMissingValue);
            }
            collected.emplace(key, AttachmentValue(std::move(data), duration));
          }

          return ::fpromise::ok(std::move(collected));
        }));
  };

  for (ActiveProvider& active : providers_) {
    collect_from(active.provider, active.keys);
  }

  AttachmentKeys matched_opt_in_keys;
  for (ActiveProvider& active : opt_in_providers_) {
    AttachmentKeys requested_keys = FilterKeys(opt_in_keys, active.keys);
    if (!requested_keys.empty()) {
      matched_opt_in_keys.insert(requested_keys.begin(), requested_keys.end());
      collect_from(active.provider, std::move(requested_keys));
    }
  }

  Attachments unmatched_opt_in;
  for (const AttachmentKey& key : opt_in_keys) {
    if (matched_opt_in_keys.contains(key)) {
      continue;
    }
    if (allowlist_.contains(key)) {
      FX_LOGS(WARNING) << "Requested opt-in attachment \"" << key << "\" is already allowlisted";
      continue;
    }
    FX_LOGS(WARNING) << "Requested opt-in attachment \"" << key << "\" has no provider";
    unmatched_opt_in.emplace(key, AttachmentValue(Error::kLogicError, zx::duration(0)));
  }

  // Complete the collection after |timeout| elapses.
  fxl::WeakPtr<AttachmentManager> self = weak_factory_.GetWeakPtr();
  async::PostDelayedTask(
      dispatcher_,
      [ticket, self, started_providers = std::move(started_providers)] {
        if (self) {
          for (AttachmentProvider* provider : started_providers) {
            provider->ForceCompletion(ticket, Error::kTimeout);
          }
        }
      },
      timeout);

  auto join = ::fpromise::join_promise_vector(std::move(promises));
  using result_t = decltype(join)::value_type;

  return join.and_then([unmatched_opt_in = std::move(unmatched_opt_in)](result_t& results) mutable {
    Attachments attachments = std::move(unmatched_opt_in);
    for (auto& result : results) {
      FX_CHECK(result.is_ok());
      Attachments collected = result.take_value();
      attachments.merge(collected);
      FX_CHECK(collected.empty()) << "Duplicate attachment key: " << collected.begin()->first;
    }

    return ::fpromise::ok(std::move(attachments));
  });
}

}  // namespace forensics::feedback
