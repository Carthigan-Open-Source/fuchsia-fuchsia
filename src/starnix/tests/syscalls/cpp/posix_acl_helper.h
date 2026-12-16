// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_STARNIX_TESTS_SYSCALLS_CPP_POSIX_ACL_HELPER_H_
#define SRC_STARNIX_TESTS_SYSCALLS_CPP_POSIX_ACL_HELPER_H_

#include <lib/fit/result.h>

#include <cstdint>
#include <ostream>
#include <string>
#include <vector>

#include <linux/posix_acl.h>
#include <linux/posix_acl_xattr.h>

namespace posix_acl_helper {

inline constexpr char kAccessXattr[] = "system.posix_acl_access";
inline constexpr char kDefaultXattr[] = "system.posix_acl_default";

inline constexpr uint32_t kAclXattrVersion = POSIX_ACL_XATTR_VERSION;
inline constexpr uint32_t kUndefinedId = static_cast<uint32_t>(ACL_UNDEFINED_ID);

inline constexpr uint16_t kTagUserObj = ACL_USER_OBJ;
inline constexpr uint16_t kTagUser = ACL_USER;
inline constexpr uint16_t kTagGroupObj = ACL_GROUP_OBJ;
inline constexpr uint16_t kTagGroup = ACL_GROUP;
inline constexpr uint16_t kTagMask = ACL_MASK;
inline constexpr uint16_t kTagOther = ACL_OTHER;

inline constexpr uint16_t kPermNone = 0;
inline constexpr uint16_t kPermExec = ACL_EXECUTE;
inline constexpr uint16_t kPermWrite = ACL_WRITE;
inline constexpr uint16_t kPermRead = ACL_READ;
inline constexpr uint16_t kPermRW = ACL_READ | ACL_WRITE;
inline constexpr uint16_t kPermRX = ACL_READ | ACL_EXECUTE;
inline constexpr uint16_t kPermWX = ACL_WRITE | ACL_EXECUTE;
inline constexpr uint16_t kPermRWX = ACL_READ | ACL_WRITE | ACL_EXECUTE;

struct AclEntry {
  uint16_t tag = 0;
  uint16_t perm = 0;
  uint32_t id = kUndefinedId;

  bool operator==(const AclEntry& other) const = default;
};

std::ostream& operator<<(std::ostream& os, const AclEntry& entry);

constexpr AclEntry UserObj(uint16_t perm) {
  return AclEntry{.tag = kTagUserObj, .perm = perm, .id = kUndefinedId};
}
constexpr AclEntry User(uint32_t uid, uint16_t perm) {
  return AclEntry{.tag = kTagUser, .perm = perm, .id = uid};
}
constexpr AclEntry GroupObj(uint16_t perm) {
  return AclEntry{.tag = kTagGroupObj, .perm = perm, .id = kUndefinedId};
}
constexpr AclEntry Group(uint32_t gid, uint16_t perm) {
  return AclEntry{.tag = kTagGroup, .perm = perm, .id = gid};
}
constexpr AclEntry Mask(uint16_t perm) {
  return AclEntry{.tag = kTagMask, .perm = perm, .id = kUndefinedId};
}
constexpr AclEntry Other(uint16_t perm) {
  return AclEntry{.tag = kTagOther, .perm = perm, .id = kUndefinedId};
}

// Encodes `entries` into the Linux v2 POSIX ACL xattr binary wire format.
std::vector<uint8_t> EncodeAcl(const std::vector<AclEntry>& entries,
                               uint32_t version = kAclXattrVersion);

// Decodes a Linux v2 POSIX ACL xattr binary payload into `AclEntry` values.
fit::result<int, std::vector<AclEntry>> DecodeAcl(const std::vector<uint8_t>& bytes);

// Convenience wrappers around `setxattr`, `fsetxattr`, `getxattr`, and `fgetxattr`.
int SetAcl(const std::string& path, const char* xattr_name, const std::vector<AclEntry>& entries,
           int flags = 0);
int FSetAcl(int fd, const char* xattr_name, const std::vector<AclEntry>& entries, int flags = 0);

fit::result<int, std::vector<AclEntry>> GetAcl(const std::string& path, const char* xattr_name);
fit::result<int, std::vector<AclEntry>> FGetAcl(int fd, const char* xattr_name);

}  // namespace posix_acl_helper

#endif  // SRC_STARNIX_TESTS_SYSCALLS_CPP_POSIX_ACL_HELPER_H_
