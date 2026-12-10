// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZIRCON_UTILS_H_
#define SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZIRCON_UTILS_H_

#include <lib/zx/job.h>
#include <lib/zx/object.h>
#include <lib/zx/process.h>
#include <lib/zx/result.h>
#include <lib/zx/thread.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <limits>
#include <span>
#include <string>
#include <type_traits>
#include <utility>
#include <vector>

namespace debug_agent::zircon {

// This file contains low-level helpers for dealing with Zircon primitives.
//
// These should only be used by _zircon implementation files that aren't mocked. Normal callers
// (e.g. debugged_thread.cc) should go through the wrappers like ThreadHandle which allow mocking.
// These helpers are very low-level functions for use by the non-mocked implementations.
//
// These functions should work in terms of zx::* primitives and not ProcessHandle, etc.

// Queries a variable-length Zircon object info topic, retrying with headroom if the kernel reports
// additional records concurrently.
template <typename T>
zx::result<std::vector<T>> GetInfoVector(const zx::object_base& object,
                                         zx_object_info_topic_t topic) {
  static_assert(std::is_trivially_copyable_v<T>);
  constexpr size_t kMaxAttempts = 8;
  size_t avail = 0;
  if (zx_status_t status = object.get_info(topic, nullptr, 0, nullptr, &avail); status != ZX_OK) {
    return zx::error(status);
  }
  std::vector<T> out;
  for (size_t attempt = 0; attempt < kMaxAttempts; ++attempt) {
    if (avail == 0) {
      return zx::ok(std::vector<T>{});
    }
    constexpr size_t kMaxCount = std::numeric_limits<size_t>::max() / sizeof(T);
    if (avail > kMaxCount) {
      return zx::error(ZX_ERR_BUFFER_TOO_SMALL);
    }
    const size_t headroom = std::max<size_t>(avail / 4, 8);
    out.resize(avail + std::min(headroom, kMaxCount - avail));
    size_t actual = 0;
    if (zx_status_t status =
            object.get_info(topic, out.data(), out.size() * sizeof(T), &actual, &avail);
        status != ZX_OK) {
      return zx::error(status);
    }
    if (actual >= avail) {
      out.resize(actual);
      return zx::ok(std::move(out));
    }
  }
  return zx::error(ZX_ERR_BUFFER_TOO_SMALL);
}

// Returns the koid of |object|, or the underlying Zircon error status.
zx::result<zx_koid_t> GetObjectKoid(const zx::object_base& object);

// Returns ZX_KOID_INVALID on failure.
zx_koid_t KoidForObject(const zx::object_base& object);

// Returns empty string on failure.
std::string NameForObject(const zx::object_base& object);

// Returns the given type of child koids.
std::vector<zx_koid_t> GetChildKoids(const zx::object_base& parent, uint32_t child_kind);

// Returns the given child objects. Will be empty on failure.
std::vector<zx::thread> GetChildThreads(const zx::process& process);
std::vector<zx::process> GetChildProcesses(const zx::job& job);
std::vector<zx::job> GetChildJobs(const zx::job& job);

struct SharedAspaceInfo {
  const zx_info_maps_t* shared_map = nullptr;
  // True if the process owns the shared address space (single aspace above USER_ASPACE_BASE);
  // false if it is a restricted-mode child with both a private and a shared aspace.
  bool is_owner = false;
};

// Inspects ZX_INFO_MAPS_TYPE_ASPACE entries in |maps| and returns the shared aspace entry (if any)
// along with whether this process is its owner or a restricted-mode child.
SharedAspaceInfo FindSharedAspace(std::span<const zx_info_maps_t> maps);

}  // namespace debug_agent::zircon

#endif  // SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZIRCON_UTILS_H_
