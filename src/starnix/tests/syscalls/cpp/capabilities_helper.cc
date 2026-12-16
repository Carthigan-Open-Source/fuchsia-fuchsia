// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#include "src/starnix/tests/syscalls/cpp/capabilities_helper.h"

#include <endian.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/xattr.h>
#include <unistd.h>

#include <algorithm>
#include <charconv>
#include <filesystem>
#include <limits>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/capability.h>
#include <linux/prctl.h>

#include "src/lib/files/file.h"
#include "src/lib/fxl/strings/join_strings.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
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

std::string CapabilityName(int cap) {
  switch (cap) {
#define CAP_CASE(name) \
  case name:           \
    return #name
    CAP_CASE(CAP_CHOWN);
    CAP_CASE(CAP_DAC_OVERRIDE);
    CAP_CASE(CAP_DAC_READ_SEARCH);
    CAP_CASE(CAP_FOWNER);
    CAP_CASE(CAP_FSETID);
    CAP_CASE(CAP_KILL);
    CAP_CASE(CAP_SETGID);
    CAP_CASE(CAP_SETUID);
    CAP_CASE(CAP_SETPCAP);
    CAP_CASE(CAP_LINUX_IMMUTABLE);
    CAP_CASE(CAP_NET_BIND_SERVICE);
    CAP_CASE(CAP_NET_BROADCAST);
    CAP_CASE(CAP_NET_ADMIN);
    CAP_CASE(CAP_NET_RAW);
    CAP_CASE(CAP_IPC_LOCK);
    CAP_CASE(CAP_IPC_OWNER);
    CAP_CASE(CAP_SYS_MODULE);
    CAP_CASE(CAP_SYS_RAWIO);
    CAP_CASE(CAP_SYS_CHROOT);
    CAP_CASE(CAP_SYS_PTRACE);
    CAP_CASE(CAP_SYS_PACCT);
    CAP_CASE(CAP_SYS_ADMIN);
    CAP_CASE(CAP_SYS_BOOT);
    CAP_CASE(CAP_SYS_NICE);
    CAP_CASE(CAP_SYS_RESOURCE);
    CAP_CASE(CAP_SYS_TIME);
    CAP_CASE(CAP_SYS_TTY_CONFIG);
    CAP_CASE(CAP_MKNOD);
    CAP_CASE(CAP_LEASE);
    CAP_CASE(CAP_AUDIT_WRITE);
    CAP_CASE(CAP_AUDIT_CONTROL);
    CAP_CASE(CAP_SETFCAP);
    CAP_CASE(CAP_MAC_OVERRIDE);
    CAP_CASE(CAP_MAC_ADMIN);
    CAP_CASE(CAP_SYSLOG);
    CAP_CASE(CAP_WAKE_ALARM);
    CAP_CASE(CAP_BLOCK_SUSPEND);
    CAP_CASE(CAP_AUDIT_READ);
#ifdef CAP_PERFMON
    CAP_CASE(CAP_PERFMON);
#else
    case 38:
      return "CAP_PERFMON";
#endif
#ifdef CAP_BPF
    CAP_CASE(CAP_BPF);
#else
    case 39:
      return "CAP_BPF";
#endif
#ifdef CAP_CHECKPOINT_RESTORE
    CAP_CASE(CAP_CHECKPOINT_RESTORE);
#else
    case 40:
      return "CAP_CHECKPOINT_RESTORE";
#endif
#undef CAP_CASE
    default:
      return "CAP(" + std::to_string(cap) + ")";
  }
}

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

::testing::AssertionResult HasCapabilitiesInSet(std::initializer_list<int> caps,
                                                __u32 __user_cap_data_struct::*set,
                                                std::string_view set_name) {
  __user_cap_data_struct data[_LINUX_CAPABILITY_U32S_3] = {};
  if (CapGet(data) < 0) {
    int err = errno;
    return ::testing::AssertionFailure()
           << "capget failed: " << strerror(err) << " (" << err << ")";
  }
  std::vector<std::string> missing;
  for (int cap : caps) {
    if (!IsValidCap(cap)) {
      missing.push_back(CapabilityName(cap) + " (invalid)");
    } else if ((data[CAP_TO_INDEX(cap)].*set & CAP_TO_MASK(cap)) == 0) {
      missing.push_back(CapabilityName(cap));
    }
  }
  if (missing.empty()) {
    return ::testing::AssertionSuccess();
  }
  return ::testing::AssertionFailure()
         << "Missing " << set_name << (missing.size() == 1 ? " capability: " : " capabilities: ")
         << fxl::JoinStrings(missing, ", ");
}

fit::result<int> ResultFromSyscall(int res) {
  if (res < 0) {
    return fit::error(errno);
  }
  return fit::ok();
}

fit::result<int> TryModifyCapabilityInSet(int cap, __u32 __user_cap_data_struct::*set,
                                          bool enable) {
  if (!IsValidCap(cap)) {
    return fit::error(EINVAL);
  }
  __user_cap_data_struct caps[_LINUX_CAPABILITY_U32S_3] = {};
  if (CapGet(caps) < 0) {
    return fit::error(errno);
  }
  if (enable) {
    caps[CAP_TO_INDEX(cap)].*set |= CAP_TO_MASK(cap);
  } else {
    caps[CAP_TO_INDEX(cap)].*set &= ~CAP_TO_MASK(cap);
  }
  return ResultFromSyscall(CapSet(caps));
}

bool UidMapFileCoversRange(const char *map_path, uint32_t max_needed_id) {
  fbl::unique_fd fd(HANDLE_EINTR(open(map_path, O_RDONLY)));
  if (!fd.is_valid()) {
    // Kernel without user namespaces exposes no uid_map/gid_map; assume full range only on ENOENT.
    return errno == ENOENT;
  }
  std::string content;
  if (!files::ReadFileDescriptorToString(fd.get(), &content)) {
    return false;
  }
  return UidMapCoversRange(content, max_needed_id);
}

}  // namespace

// Drops all capabilities from the effective, permitted, and inheritable sets.
void DropAllCapabilities() {
  __user_cap_data_struct caps[_LINUX_CAPABILITY_U32S_3] = {{0, 0, 0}};
  SAFE_SYSCALL(CapSet(caps));
}

// Replaces the thread's capability sets in a single `capset(2)` call so that only `keep_cap` is
// present in `effective` and `permitted`, and `inheritable` is cleared.
void KeepOnlyCapability(int keep_cap) {
  ASSERT_TRUE(IsValidCap(keep_cap)) << "Invalid capability: " << keep_cap;
  __user_cap_data_struct caps[_LINUX_CAPABILITY_U32S_3] = {};
  caps[CAP_TO_INDEX(keep_cap)].effective = CAP_TO_MASK(keep_cap);
  caps[CAP_TO_INDEX(keep_cap)].permitted = CAP_TO_MASK(keep_cap);
  ASSERT_THAT(CapSet(caps), SyscallSucceeds());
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

::testing::AssertionResult HasCapabilities(std::initializer_list<int> caps) {
  return HasCapabilitiesInSet(caps, &__user_cap_data_struct::effective, "effective");
}

::testing::AssertionResult HasPermittedCapabilities(std::initializer_list<int> caps) {
  return HasCapabilitiesInSet(caps, &__user_cap_data_struct::permitted, "permitted");
}

fit::result<int> TryUnsetCapabilityPermitted(int cap) {
  return TryModifyCapabilityInSet(cap, &__user_cap_data_struct::permitted, /*enable=*/false);
}

fit::result<int> TrySetCapabilityEffective(int cap) {
  return TryModifyCapabilityInSet(cap, &__user_cap_data_struct::effective, /*enable=*/true);
}

fit::result<int> TrySetCapabilityPermitted(int cap) {
  return TryModifyCapabilityInSet(cap, &__user_cap_data_struct::permitted, /*enable=*/true);
}

fit::result<int> TrySetCapabilityAmbient(int cap) {
  return ResultFromSyscall(prctl(PR_CAP_AMBIENT, static_cast<unsigned long>(PR_CAP_AMBIENT_RAISE),
                                 static_cast<unsigned long>(cap), 0UL, 0UL));
}

// Removes a capability from the thread's effective set.
void UnsetCapabilityEffective(int cap) {
  ASSERT_THAT(TryModifyCapabilityInSet(cap, &__user_cap_data_struct::effective, /*enable=*/false),
              SyscallResultIsOk());
}

// Removes a capability from the thread's permitted set.
void UnsetCapabilityPermitted(int cap) {
  ASSERT_THAT(TryUnsetCapabilityPermitted(cap), SyscallResultIsOk());
}

// Removes a capability from the thread's inheritable set.
void UnsetCapabilityInheritable(int cap) {
  ASSERT_THAT(TryModifyCapabilityInSet(cap, &__user_cap_data_struct::inheritable, /*enable=*/false),
              SyscallResultIsOk());
}

// Removes a capability from the thread's ambient set.
void UnsetCapabilityAmbient(int cap) {
  ASSERT_THAT(prctl(PR_CAP_AMBIENT, static_cast<unsigned long>(PR_CAP_AMBIENT_LOWER),
                    static_cast<unsigned long>(cap), 0UL, 0UL),
              SyscallSucceeds());
}

// Removes a capability from the thread's bounding set.
void UnsetCapabilityBounding(int cap) {
  ASSERT_THAT(prctl(PR_CAPBSET_DROP, static_cast<unsigned long>(cap), 0UL, 0UL, 0UL),
              SyscallSucceeds());
}

// Sets a capability in the thread's effective set.
void SetCapabilityEffective(int cap) {
  ASSERT_THAT(TrySetCapabilityEffective(cap), SyscallResultIsOk());
}

// Sets a capability in the thread's permitted set.
void SetCapabilityPermitted(int cap) {
  ASSERT_THAT(TrySetCapabilityPermitted(cap), SyscallResultIsOk());
}

// Sets a capability in the thread's inheritable set.
void SetCapabilityInheritable(int cap) {
  ASSERT_THAT(TryModifyCapabilityInSet(cap, &__user_cap_data_struct::inheritable, /*enable=*/true),
              SyscallResultIsOk());
}

// Sets a capability in the thread's ambient set.
void SetCapabilityAmbient(int cap) {
  ASSERT_THAT(TrySetCapabilityAmbient(cap), SyscallResultIsOk());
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

fit::result<int, int> GetLastCap() {
  fbl::unique_fd fd(HANDLE_EINTR(open("/proc/sys/kernel/cap_last_cap", O_RDONLY)));
  if (!fd.is_valid()) {
    return fit::error(errno);
  }
  std::string content;
  if (!files::ReadFileDescriptorToString(fd.get(), &content)) {
    return fit::error(errno);
  }
  int cap_last_cap = -1;
  const char *begin = content.data();
  const char *end = begin + content.size();
  auto [ptr, ec] = std::from_chars(begin, end, cap_last_cap);
  if (ec != std::errc() || ptr == begin || (ptr != end && *ptr != '\n') || cap_last_cap < 0) {
    return fit::error(EINVAL);
  }
  return fit::ok(cap_last_cap);
}

bool UidMapCoversRange(std::string_view map_contents, uint32_t max_needed_id) {
  auto skip_ws = [](std::string_view &sv) {
    while (!sv.empty() && (sv.front() == ' ' || sv.front() == '\t' || sv.front() == '\r')) {
      sv.remove_prefix(1);
    }
  };
  auto parse_u64 = [&](std::string_view &sv, uint64_t &out) {
    skip_ws(sv);
    if (sv.empty()) {
      return false;
    }
    const char *begin = sv.data();
    const char *end = begin + sv.size();
    auto [ptr, ec] = std::from_chars(begin, end, out);
    if (ec != std::errc() || ptr == begin) {
      return false;
    }
    if (ptr != end && *ptr != ' ' && *ptr != '\t' && *ptr != '\r') {
      return false;
    }
    sv.remove_prefix(static_cast<size_t>(ptr - begin));
    return true;
  };

  std::vector<std::pair<uint64_t, uint64_t>> extents;
  while (!map_contents.empty()) {
    size_t nl = map_contents.find('\n');
    std::string_view line =
        nl == std::string_view::npos ? map_contents : map_contents.substr(0, nl);
    map_contents = nl == std::string_view::npos ? std::string_view{} : map_contents.substr(nl + 1);

    skip_ws(line);
    if (line.empty()) {
      continue;
    }
    uint64_t inside_start = 0;
    uint64_t outside_start = 0;
    uint64_t length = 0;
    if (!parse_u64(line, inside_start) || !parse_u64(line, outside_start) ||
        !parse_u64(line, length) || length == 0) {
      return false;
    }
    skip_ws(line);
    if (!line.empty()) {
      return false;
    }
    uint64_t inside_end = inside_start > std::numeric_limits<uint64_t>::max() - length
                              ? std::numeric_limits<uint64_t>::max()
                              : inside_start + length;
    extents.emplace_back(inside_start, inside_end);
  }
  std::ranges::sort(extents);
  uint64_t covered_end = 0;
  const uint64_t target_end = static_cast<uint64_t>(max_needed_id) + 1;
  for (const auto &[start, end] : extents) {
    if (start > covered_end) {
      break;
    }
    covered_end = std::max(covered_end, end);
    if (covered_end >= target_end) {
      return true;
    }
  }
  return false;
}

bool CanSwitchUids(uint32_t max_needed_id) {
  if (!HasCapabilityEffective(CAP_SETUID) || !HasCapabilityEffective(CAP_SETGID)) {
    return false;
  }
  return UidMapFileCoversRange("/proc/self/uid_map", max_needed_id) &&
         UidMapFileCoversRange("/proc/self/gid_map", max_needed_id);
}

::testing::AssertionResult SwitchToUnprivilegedUser(uid_t uid, gid_t gid, bool keep_caps,
                                                    const std::vector<gid_t> &groups) {
  if (groups.empty()) {
    int ngroups = getgroups(0, nullptr);
    if (ngroups < 0) {
      int err = errno;
      return ::testing::AssertionFailure()
             << "getgroups(0, nullptr) failed: " << strerror(err) << " (" << err << ")";
    }
    if (ngroups > 0 && setgroups(0, nullptr) != 0) {
      int err = errno;
      return ::testing::AssertionFailure()
             << "setgroups(0, nullptr) failed: " << strerror(err) << " (" << err << ")";
    }
  } else if (setgroups(groups.size(), groups.data()) != 0) {
    int err = errno;
    return ::testing::AssertionFailure()
           << "setgroups(" << groups.size() << ") failed: " << strerror(err) << " (" << err << ")";
  }
  if (setresgid(gid, gid, gid) != 0) {
    int err = errno;
    return ::testing::AssertionFailure() << "setresgid(" << gid << ", " << gid << ", " << gid
                                         << ") failed: " << strerror(err) << " (" << err << ")";
  }
  int current_keep_caps = prctl(PR_GET_KEEPCAPS, 0UL, 0UL, 0UL, 0UL);
  if (current_keep_caps < 0) {
    int err = errno;
    return ::testing::AssertionFailure()
           << "prctl(PR_GET_KEEPCAPS) failed: " << strerror(err) << " (" << err << ")";
  }
  unsigned long expected_keep_caps = keep_caps ? 1UL : 0UL;
  if (static_cast<unsigned long>(current_keep_caps) != expected_keep_caps &&
      prctl(PR_SET_KEEPCAPS, expected_keep_caps, 0UL, 0UL, 0UL) != 0) {
    int err = errno;
    return ::testing::AssertionFailure() << "prctl(PR_SET_KEEPCAPS, " << expected_keep_caps
                                         << ") failed: " << strerror(err) << " (" << err << ")";
  }
  if (setresuid(uid, uid, uid) != 0) {
    int err = errno;
    return ::testing::AssertionFailure() << "setresuid(" << uid << ", " << uid << ", " << uid
                                         << ") failed: " << strerror(err) << " (" << err << ")";
  }
  return ::testing::AssertionSuccess();
}

::testing::AssertionResult CheckResUid(uid_t expected_ruid, uid_t expected_euid,
                                       uid_t expected_suid) {
  uid_t ruid = 0, euid = 0, suid = 0;
  if (getresuid(&ruid, &euid, &suid) != 0) {
    int err = errno;
    return ::testing::AssertionFailure()
           << "getresuid() failed: " << strerror(err) << " (" << err << ")";
  }
  if (ruid != expected_ruid || euid != expected_euid || suid != expected_suid) {
    return ::testing::AssertionFailure()
           << "expected (ruid, euid, suid) = (" << expected_ruid << ", " << expected_euid << ", "
           << expected_suid << "), got (" << ruid << ", " << euid << ", " << suid << ")";
  }
  return ::testing::AssertionSuccess();
}

::testing::AssertionResult CheckResGid(gid_t expected_rgid, gid_t expected_egid,
                                       gid_t expected_sgid) {
  gid_t rgid = 0, egid = 0, sgid = 0;
  if (getresgid(&rgid, &egid, &sgid) != 0) {
    int err = errno;
    return ::testing::AssertionFailure()
           << "getresgid() failed: " << strerror(err) << " (" << err << ")";
  }
  if (rgid != expected_rgid || egid != expected_egid || sgid != expected_sgid) {
    return ::testing::AssertionFailure()
           << "expected (rgid, egid, sgid) = (" << expected_rgid << ", " << expected_egid << ", "
           << expected_sgid << "), got (" << rgid << ", " << egid << ", " << sgid << ")";
  }
  return ::testing::AssertionSuccess();
}

}  // namespace test_helper
