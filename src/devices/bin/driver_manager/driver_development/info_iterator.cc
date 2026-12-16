// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/bin/driver_manager/driver_development/info_iterator.h"

namespace fdd = fuchsia_driver_development;

namespace driver_development {

namespace {

constexpr size_t kMaxEntries = 7;
constexpr size_t kMaxDriverHostEntries = 4;

template <typename T, typename Completer>
void ReplyNextBatch(size_t& offset, std::vector<T>& list, Completer& completer) {
  if (offset >= list.size()) {
    completer.Reply(fidl::VectorView<T>{});
    return;
  }

  auto result = cpp20::span(&list[offset], std::min(kMaxEntries, list.size() - offset));
  offset += result.size();
  completer.Reply(fidl::VectorView<T>::FromExternal(result.data(), result.size()));
}

}  // namespace

void DeviceInfoIterator::GetNext(GetNextCompleter::Sync& completer) {
  ReplyNextBatch(offset_, list_, completer);
}

void DriverHostInfoIterator::GetNext(GetNextCompleter::Sync& completer) {
  std::vector<fdd::DriverHostInfo> result;
  std::ranges::move(list_ | std::views::take(kMaxDriverHostEntries), std::back_inserter(result));
  list_.erase(list_.begin(), list_.begin() + std::min<size_t>(kMaxDriverHostEntries, list_.size()));

  completer.Reply(std::move(result));
}

void CompositeInfoIterator::GetNext(GetNextCompleter::Sync& completer) {
  ReplyNextBatch(offset_, list_, completer);
}

void CompositeNodeSpecIterator::GetNext(GetNextCompleter::Sync& completer) {
  ReplyNextBatch(offset_, list_, completer);
}

}  // namespace driver_development
