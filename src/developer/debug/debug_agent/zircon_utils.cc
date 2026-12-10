// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/zircon_utils.h"

#include <lib/syslog/cpp/macros.h>
#include <string.h>

#include <cstdint>

namespace debug_agent::zircon {

namespace {

// From USER_ASPACE_BASE in zircon/kernel/arch/<target_arch>/include/arch/kernel_aspace.h.
// Currently identical across all supported target architectures.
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

zx::result<zx_koid_t> GetObjectKoid(const zx::object_base& object) {
  zx_info_handle_basic_t info = {};
  if (zx_status_t status =
          object.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr);
      status != ZX_OK) {
    return zx::error(status);
  }
  return zx::ok(info.koid);
}

zx_koid_t KoidForObject(const zx::object_base& object) {
  return GetObjectKoid(object).value_or(ZX_KOID_INVALID);
}

std::string NameForObject(const zx::object_base& object) {
  char name[ZX_MAX_NAME_LEN] = {};
  if (object.get_property(ZX_PROP_NAME, name, sizeof(name)) != ZX_OK) {
    return {};
  }
  return std::string(name, strnlen(name, sizeof(name)));
}

std::vector<zx_koid_t> GetChildKoids(const zx::object_base& parent, uint32_t child_kind) {
  return GetInfoVector<zx_koid_t>(parent, child_kind).value_or(std::vector<zx_koid_t>{});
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

}  // namespace debug_agent::zircon
