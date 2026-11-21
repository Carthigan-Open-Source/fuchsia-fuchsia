// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"

#include <endian.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/xattr.h>
#include <unistd.h>

#include <filesystem>

#include <gtest/gtest.h>
#include <linux/capability.h>
#include <linux/prctl.h>

#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace test_helper {

namespace {

int CapGet(__user_cap_data_struct (&caps)[_LINUX_CAPABILITY_U32S_3]) {
  __user_cap_header_struct header = {.version = _LINUX_CAPABILITY_VERSION_3, .pid = 0};
  return static_cast<int>(syscall(SYS_capget, &header, &caps));
}

int CapSet(const __user_cap_data_struct (&caps)[_LINUX_CAPABILITY_U32S_3]) {
  __user_cap_header_struct header = {.version = _LINUX_CAPABILITY_VERSION_3, .pid = 0};
  return static_cast<int>(syscall(SYS_capset, &header, &caps));
}

bool IsValidCap(int cap) { return cap >= 0 && CAP_TO_INDEX(cap) < _LINUX_CAPABILITY_U32S_3; }

bool HasCapabilityInSet(int cap, __u32 __user_cap_data_struct::*set) {
  if (!IsValidCap(cap)) {
    ADD_FAILURE() << "Invalid capability: " << cap;
    errno = EINVAL;
    return false;
  }
  __user_cap_data_struct caps[_LINUX_CAPABILITY_U32S_3] = {};
  if (CapGet(caps) < 0) {
    int err = errno;
    ADD_FAILURE() << "capget failed: " << strerror(err);
    errno = err;
    return false;
  }
  return (caps[CAP_TO_INDEX(cap)].*set & CAP_TO_MASK(cap)) != 0;
}

void ModifyCapabilityInSet(int cap, __u32 __user_cap_data_struct::*set, bool enable) {
  ASSERT_TRUE(IsValidCap(cap)) << "Invalid capability: " << cap;
  __user_cap_data_struct caps[_LINUX_CAPABILITY_U32S_3] = {};
  SAFE_SYSCALL(CapGet(caps));
  if (enable) {
    caps[CAP_TO_INDEX(cap)].*set |= CAP_TO_MASK(cap);
  } else {
    caps[CAP_TO_INDEX(cap)].*set &= ~CAP_TO_MASK(cap);
  }
  SAFE_SYSCALL(CapSet(caps));
}

}  // namespace

// Drops all capabilities from the effective, permitted, and inheritable sets.
void DropAllCapabilities() {
  __user_cap_data_struct caps[_LINUX_CAPABILITY_U32S_3] = {{0, 0, 0}};
  SAFE_SYSCALL(CapSet(caps));
}

// Checks if a capability is in the effective set.
bool HasCapability(int cap) { return HasCapabilityEffective(cap); }

// Unsets a capability from the effective set.
void UnsetCapability(int cap) { UnsetCapabilityEffective(cap); }

// Checks whether a capability is in the thread's effective set.
bool HasCapabilityEffective(int cap) {
  return HasCapabilityInSet(cap, &__user_cap_data_struct::effective);
}

// Checks whether a capability is in the thread's permitted set.
bool HasCapabilityPermitted(int cap) {
  return HasCapabilityInSet(cap, &__user_cap_data_struct::permitted);
}

// Checks whether a capability is in the thread's inheritable set.
bool HasCapabilityInheritable(int cap) {
  return HasCapabilityInSet(cap, &__user_cap_data_struct::inheritable);
}

bool HasCapabilityAmbient(int cap) {
  return SAFE_SYSCALL(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_IS_SET, cap, 0, 0)) == 1;
}

bool HasCapabilityBounding(int cap) { return SAFE_SYSCALL(prctl(PR_CAPBSET_READ, cap)) == 1; }

// Removes a capability from the thread's effective set.
void UnsetCapabilityEffective(int cap) {
  ModifyCapabilityInSet(cap, &__user_cap_data_struct::effective, /*enable=*/false);
}

// Removes a capability from the thread's permitted set.
void UnsetCapabilityPermitted(int cap) {
  ModifyCapabilityInSet(cap, &__user_cap_data_struct::permitted, /*enable=*/false);
}

// Removes a capability from the thread's inheritable set.
void UnsetCapabilityInheritable(int cap) {
  ModifyCapabilityInSet(cap, &__user_cap_data_struct::inheritable, /*enable=*/false);
}

// Removes a capability from the thread's ambient set.
void UnsetCapabilityAmbient(int cap) {
  SAFE_SYSCALL(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_LOWER, cap, 0, 0));
}

// Removes a capability from the thread's bounding set.
void UnsetCapabilityBounding(int cap) { SAFE_SYSCALL(prctl(PR_CAPBSET_DROP, cap)); }

// Sets a capability in the thread's effective set.
void SetCapabilityEffective(int cap) {
  ModifyCapabilityInSet(cap, &__user_cap_data_struct::effective, /*enable=*/true);
}

// Sets a capability in the thread's permitted set.
void SetCapabilityPermitted(int cap) {
  ModifyCapabilityInSet(cap, &__user_cap_data_struct::permitted, /*enable=*/true);
}

// Sets a capability in the thread's inheritable set.
void SetCapabilityInheritable(int cap) {
  ModifyCapabilityInSet(cap, &__user_cap_data_struct::inheritable, /*enable=*/true);
}

// Sets a capability in the thread's ambient set.
void SetCapabilityAmbient(int cap) {
  SAFE_SYSCALL(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_RAISE, cap, 0L, 0L));
}

void DropAllAmbientCapabilities() {
  SAFE_SYSCALL(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0L, 0L, 0L));
}

int SetFileCapabilitiesV2(const std::filesystem::path &path, uint64_t permitted,
                          uint64_t inheritable, bool effective) {
  uint32_t magic = VFS_CAP_REVISION_2;
  if (effective) {
    magic |= VFS_CAP_FLAGS_EFFECTIVE;
  }

  vfs_cap_data cap_data{};
  cap_data.magic_etc = htole32(magic);
  cap_data.data[0].permitted = htole32(static_cast<uint32_t>(permitted));
  cap_data.data[0].inheritable = htole32(static_cast<uint32_t>(inheritable));
  cap_data.data[1].permitted = htole32(static_cast<uint32_t>(permitted >> 32u));
  cap_data.data[1].inheritable = htole32(static_cast<uint32_t>(inheritable >> 32u));
  return setxattr(path.c_str(), "security.capability", &cap_data, sizeof(cap_data), 0);
}

}  // namespace test_helper
