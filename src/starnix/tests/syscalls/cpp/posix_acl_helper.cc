// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/starnix/tests/syscalls/cpp/posix_acl_helper.h"

#include <endian.h>
#include <errno.h>
#include <sys/types.h>
#include <sys/xattr.h>

#include <cstring>
#include <ios>
#include <utility>

#include <linux/posix_acl_xattr.h>

#include "src/starnix/tests/syscalls/cpp/test_helper.h"

namespace posix_acl_helper {

namespace {

static_assert(sizeof(posix_acl_xattr_header) == 4);
static_assert(sizeof(posix_acl_xattr_entry) == 8);

template <typename Syscall>
int WriteAclBuffer(const std::vector<AclEntry>& entries, Syscall&& syscall_fn) {
  int res = -1;
  int saved_errno = 0;
  {
    std::vector<uint8_t> encoded = EncodeAcl(entries);
    res = syscall_fn(encoded.data(), encoded.size());
    saved_errno = errno;
  }
  errno = saved_errno;
  return res;
}

template <typename Syscall>
fit::result<int, std::vector<AclEntry>> GetAclImpl(Syscall&& syscall_fn) {
  auto buf = test_helper::ReadXattrBuffer<uint8_t>(std::forward<Syscall>(syscall_fn));
  if (buf.is_error()) {
    return buf.take_error();
  }
  return DecodeAcl(buf.value());
}

}  // namespace

std::ostream& operator<<(std::ostream& os, const AclEntry& entry) {
  const std::ios_base::fmtflags saved_flags = os.flags();
  os << "AclEntry{tag=0x" << std::noshowbase << std::hex << entry.tag << ", perm=" << std::dec
     << entry.perm;
  if (entry.id != kUndefinedId) {
    os << ", id=" << entry.id;
  }
  os << "}";
  os.flags(saved_flags);
  return os;
}

std::vector<uint8_t> EncodeAcl(const std::vector<AclEntry>& entries, uint32_t version) {
  std::vector<uint8_t> out(sizeof(posix_acl_xattr_header) +
                           (entries.size() * sizeof(posix_acl_xattr_entry)));
  posix_acl_xattr_header hdr{.a_version = htole32(version)};
  std::memcpy(out.data(), &hdr, sizeof(hdr));
  size_t offset = sizeof(hdr);
  for (const AclEntry& entry : entries) {
    posix_acl_xattr_entry wire{
        .e_tag = htole16(entry.tag),
        .e_perm = htole16(entry.perm),
        .e_id = htole32(entry.id),
    };
    std::memcpy(out.data() + offset, &wire, sizeof(wire));
    offset += sizeof(wire);
  }
  return out;
}

fit::result<int, std::vector<AclEntry>> DecodeAcl(const std::vector<uint8_t>& bytes) {
  if (bytes.size() < sizeof(posix_acl_xattr_header) ||
      (bytes.size() - sizeof(posix_acl_xattr_header)) % sizeof(posix_acl_xattr_entry) != 0) {
    return fit::error(EINVAL);
  }
  posix_acl_xattr_header hdr{};
  std::memcpy(&hdr, bytes.data(), sizeof(hdr));
  if (le32toh(hdr.a_version) != kAclXattrVersion) {
    return fit::error(EOPNOTSUPP);
  }
  size_t count = (bytes.size() - sizeof(posix_acl_xattr_header)) / sizeof(posix_acl_xattr_entry);
  std::vector<AclEntry> entries;
  entries.reserve(count);
  size_t offset = sizeof(posix_acl_xattr_header);
  for (size_t i = 0; i < count; ++i) {
    posix_acl_xattr_entry wire{};
    std::memcpy(&wire, bytes.data() + offset, sizeof(wire));
    offset += sizeof(wire);
    entries.push_back(AclEntry{
        .tag = le16toh(wire.e_tag),
        .perm = le16toh(wire.e_perm),
        .id = le32toh(wire.e_id),
    });
  }
  return fit::ok(std::move(entries));
}

int SetAcl(const std::string& path, const char* xattr_name, const std::vector<AclEntry>& entries,
           int flags) {
  return WriteAclBuffer(entries, [&](const uint8_t* data, size_t size) {
    return setxattr(path.c_str(), xattr_name, data, size, flags);
  });
}

int FSetAcl(int fd, const char* xattr_name, const std::vector<AclEntry>& entries, int flags) {
  return WriteAclBuffer(entries, [&](const uint8_t* data, size_t size) {
    return fsetxattr(fd, xattr_name, data, size, flags);
  });
}

fit::result<int, std::vector<AclEntry>> GetAcl(const std::string& path, const char* xattr_name) {
  return GetAclImpl(
      [&](uint8_t* data, size_t len) { return getxattr(path.c_str(), xattr_name, data, len); });
}

fit::result<int, std::vector<AclEntry>> FGetAcl(int fd, const char* xattr_name) {
  return GetAclImpl(
      [&](uint8_t* data, size_t len) { return fgetxattr(fd, xattr_name, data, len); });
}

}  // namespace posix_acl_helper
