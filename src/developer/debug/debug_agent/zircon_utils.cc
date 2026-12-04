// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/zircon_utils.h"

#include <lib/syslog/cpp/macros.h>

namespace debug_agent {
namespace zircon {

namespace {

// From USER_ASPACE_BASE in zircon/kernel/arch/<target_arch>/include/arch/kernel_aspace.h
// Currently this is the same for all target architectures, so we don't need any special casing.
constexpr uintptr_t kUserAspaceBase = 0x0000000000200000UL;

template <typename ResultObject>
std::vector<ResultObject> GetChildObjects(const zx::object_base& parent, uint32_t child_kind) {
  auto koids = GetChildKoids(parent, child_kind);

  std::vector<ResultObject> result;
  result.reserve(koids.size());

  for (zx_koid_t koid : koids) {
    zx_handle_t handle;
    if (zx_object_get_child(parent.get(), koid, ZX_RIGHT_SAME_RIGHTS, &handle) == ZX_OK)
      result.push_back(ResultObject(handle));
  }
  return result;
}

}  // namespace

zx_koid_t KoidForObject(const zx::object_base& object) {
  zx_info_handle_basic_t info;
  if (object.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr) != ZX_OK)
    return ZX_KOID_INVALID;
  return info.koid;
}

std::string NameForObject(const zx::object_base& object) {
  char name[ZX_MAX_NAME_LEN];
  if (object.get_property(ZX_PROP_NAME, name, sizeof(name)) == ZX_OK)
    return std::string(name);
  return std::string();
}

std::vector<zx_koid_t> GetChildKoids(const zx::object_base& parent, uint32_t child_kind) {
  constexpr size_t kNumExtraKoids = 10u;

  size_t actual = 0;
  size_t available = 0;
  std::vector<zx_koid_t> result;

  // This is inherently racy, but we retry once with a bit of slop to try to get a complete list.
  for (int pass = 0; pass < 2; pass++) {
    if (actual < available)
      result.resize(available + kNumExtraKoids);
    zx_status_t status = parent.get_info(child_kind, result.data(),
                                         result.size() * sizeof(zx_koid_t), &actual, &available);
    if (status != ZX_OK || actual == available)
      break;
  }
  result.resize(actual);
  return result;
}

std::vector<zx::thread> GetChildThreads(const zx::process& process) {
  return GetChildObjects<zx::thread>(process, ZX_INFO_PROCESS_THREADS);
}

std::vector<zx::process> GetChildProcesses(const zx::job& job) {
  return GetChildObjects<zx::process>(job, ZX_INFO_JOB_PROCESSES);
}

std::vector<zx::job> GetChildJobs(const zx::job& job) {
  return GetChildObjects<zx::job>(job, ZX_INFO_JOB_CHILDREN);
}

SharedAspaceInfo FindSharedAspace(std::span<const zx_info_maps_t> maps) {
  std::vector<const zx_info_maps_t*> aspaces;
  for (const zx_info_maps_t& entry : maps) {
    if (entry.type == ZX_INFO_MAPS_TYPE_ASPACE) {
      aspaces.push_back(&entry);
    }
  }
  FX_DCHECK(aspaces.size() <= 2);
  if (aspaces.size() == 2) {
    // Having two TYPE_ASPACE entries means this process has a private aspace and a shared aspace
    // (a restricted-mode child).
    const zx_info_maps_t* shared = aspaces[0]->base > aspaces[1]->base ? aspaces[0] : aspaces[1];
    if (shared->base > kUserAspaceBase) {
      return {.shared_map = shared, .is_owner = false};
    }
  }
  if (aspaces.size() == 1 && aspaces[0]->base > kUserAspaceBase) {
    // A single TYPE_ASPACE above kUserAspaceBase means this process was created with
    // ZX_PROCESS_SHARED and owns the shared address space.
    return {.shared_map = aspaces[0], .is_owner = true};
  }
  return {};
}

}  // namespace zircon
}  // namespace debug_agent
