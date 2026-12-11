// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_STARNIX_TESTS_SELINUX_USERSPACE_AUDIT_UTILS_H_
#define SRC_STARNIX_TESTS_SELINUX_USERSPACE_AUDIT_UTILS_H_

#include <lib/fit/result.h>
#include <unistd.h>

#include <deque>
#include <string>
#include <string_view>
#include <vector>

#include <fbl/unique_fd.h>
#include <linux/audit.h>
#include <linux/netlink.h>

namespace audit_utils {

/// The `audit_status` structure in `audit.h` does not have the last
/// field, which makes it incompatible with Starnix.
/// The current sysroot version of `audit.h` is out of date.
struct audit_status {
  uint32_t mask;
  uint32_t enabled;
  uint32_t failure;
  uint32_t pid;
  uint32_t rate_limit;
  uint32_t backlog_limit;
  uint32_t lost;
  uint32_t backlog;
  union {
    uint32_t version;
    uint32_t feature_bitmap;
  };
  uint32_t backlog_wait_time;
  /// Needed for Starnix compatibility.
  uint32_t backlog_wait_time_actual;
};

struct AuditRecord {
  uint16_t type;
  std::string payload;
};

}  // namespace audit_utils

fbl::unique_fd OpenNetlinkAuditSocket();

fit::result<int, ssize_t> SendNetlinkMessage(int fd, const void* buf, size_t len);

fit::result<int, ssize_t> ReceiveNetlinkMessage(int fd, void* buf, size_t len, bool wait = true);

/// Extracts the NUL-terminated payload from a received netlink audit message.
/// Derives payload length from `recv_bytes` rather than `NLMSG_PAYLOAD`, because Linux `kauditd`
/// sets `nlmsg_len` on audit records to the payload length rather than including `nlmsghdr`.
std::string_view ExtractAuditMessage(const struct nlmsghdr* header, ssize_t recv_bytes);

/// Applies `status` via `AUDIT_SET`.
fit::result<int> SetAuditStatus(int fd, const audit_utils::audit_status& status);

/// Registers `fd` as the audit daemon for `pid`.
fit::result<int> RegisterAsAuditDaemon(int fd, pid_t pid = getpid());

fit::result<int> UnregisterAuditDaemon(int fd);

/// Registers `fd` as the audit daemon while in scope, and unregisters it on destruction.
/// `fd` must remain open for the lifetime of this object.
class ScopedAuditDaemon {
 public:
  static fit::result<int, ScopedAuditDaemon> Register(int fd);
  ScopedAuditDaemon(ScopedAuditDaemon&& other) noexcept;
  ScopedAuditDaemon& operator=(ScopedAuditDaemon&&) = delete;
  ScopedAuditDaemon(const ScopedAuditDaemon&) = delete;
  ScopedAuditDaemon& operator=(const ScopedAuditDaemon&) = delete;
  ~ScopedAuditDaemon();

  /// Receives the next netlink message, draining any messages buffered before the registration
  /// ACK before reading from the socket.
  fit::result<int, ssize_t> ReceiveMessage(void* buf, size_t len, bool wait = true);

  /// Receives the next netlink audit record (message type and NUL-trimmed payload).
  fit::result<int, audit_utils::AuditRecord> ReceiveRecord(bool wait = true);

  /// Receives netlink messages until an `AUDIT_USER_AVC` record arrives and returns its payload.
  fit::result<int, std::string> ReceiveUserAvcMessage();

 private:
  ScopedAuditDaemon(int fd, std::deque<std::vector<char>> buffered_messages);
  int fd_ = -1;
  std::deque<std::vector<char>> buffered_messages_;
};

fit::result<int, audit_utils::audit_status> GetAuditStatus(int fd);

fit::result<int> SendUserAuditMessage(int fd, int seq, const std::string& message_text,
                                      bool ack = true, uint16_t msg_type = AUDIT_USER_AVC);

#endif  // SRC_STARNIX_TESTS_SELINUX_USERSPACE_AUDIT_UTILS_H_
