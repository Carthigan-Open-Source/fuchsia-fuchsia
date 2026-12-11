// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <unistd.h>

#include <string>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <linux/audit.h>

#include "src/starnix/tests/selinux/userspace/audit_utils.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"

extern std::string GetTestPolicyName() { return "netlink_audit_policy"; }

namespace {

// Isolated in its own binary because `AUDIT_STATUS_ENABLED = 2` (`AUDIT_LOCKED`) persists until
// reboot and would break subsequent tests that mutate audit configuration.
TEST(NetlinkAuditLockedTest, LockAuditConfiguration) {
  fbl::unique_fd daemon_fd = OpenNetlinkAuditSocket();
  fbl::unique_fd sender_fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(daemon_fd.is_valid());
  ASSERT_TRUE(sender_fd.is_valid());

  {
    auto daemon = ScopedAuditDaemon::Register(daemon_fd.get());
    ASSERT_THAT(daemon, SyscallResultIsOk());

    while (daemon->ReceiveRecord(/*wait=*/false).is_ok()) {
    }

    auto initial = GetAuditStatus(sender_fd.get());
    ASSERT_THAT(initial, SyscallResultIsOk());
    ASSERT_EQ(initial->enabled, 1u);

    // Lock audit configuration (`enabled = 2`).
    audit_utils::audit_status lock{};
    lock.mask = AUDIT_STATUS_ENABLED;
    lock.enabled = 2;
    ASSERT_THAT(SetAuditStatus(sender_fd.get(), lock), SyscallResultIsOk());

    auto locked = GetAuditStatus(sender_fd.get());
    ASSERT_THAT(locked, SyscallResultIsOk());
    ASSERT_EQ(locked->enabled, 2u);

    // Subsequent configuration updates fail with `EPERM` without mutating settings.
    audit_utils::audit_status disable{};
    disable.mask = AUDIT_STATUS_ENABLED;
    disable.enabled = 0;
    EXPECT_THAT(SetAuditStatus(sender_fd.get(), disable), SyscallResultIsErrno(EPERM));
    EXPECT_THAT(SetAuditStatus(sender_fd.get(), lock), SyscallResultIsErrno(EPERM));

    audit_utils::audit_status rate{};
    rate.mask = AUDIT_STATUS_RATE_LIMIT;
    rate.rate_limit = 5;
    EXPECT_THAT(SetAuditStatus(sender_fd.get(), rate), SyscallResultIsErrno(EPERM));

    audit_utils::audit_status backlog{};
    backlog.mask = AUDIT_STATUS_BACKLOG_LIMIT;
    backlog.backlog_limit = 10;
    EXPECT_THAT(SetAuditStatus(sender_fd.get(), backlog), SyscallResultIsErrno(EPERM));

    audit_utils::audit_status failure{};
    failure.mask = AUDIT_STATUS_FAILURE;
    failure.failure = AUDIT_FAIL_SILENT;
    EXPECT_THAT(SetAuditStatus(sender_fd.get(), failure), SyscallResultIsErrno(EPERM));

    audit_utils::audit_status wait_time{};
    wait_time.mask = AUDIT_STATUS_BACKLOG_WAIT_TIME;
    wait_time.backlog_wait_time = 10;
    EXPECT_THAT(SetAuditStatus(sender_fd.get(), wait_time), SyscallResultIsErrno(EPERM));

    auto after_denied = GetAuditStatus(sender_fd.get());
    ASSERT_THAT(after_denied, SyscallResultIsOk());
    EXPECT_EQ(after_denied->enabled, 2u);
    EXPECT_EQ(after_denied->rate_limit, initial->rate_limit);
    EXPECT_EQ(after_denied->backlog_limit, initial->backlog_limit);
    EXPECT_EQ(after_denied->failure, initial->failure);

    // Resetting `AUDIT_STATUS_LOST` remains permitted while locked.
    if (initial->lost == 0u) {
      audit_utils::audit_status reset_lost{};
      reset_lost.mask = AUDIT_STATUS_LOST;
      EXPECT_THAT(SetAuditStatus(sender_fd.get(), reset_lost), SyscallResultIsOk());
    }

    // User audit messages continue to be logged while locked, and both the lock transition and
    // rejected config updates emit `AUDIT_CONFIG_CHANGE` records.
    ASSERT_THAT(SendUserAuditMessage(sender_fd.get(), /*seq=*/1, "logged_while_locked",
                                     /*ack=*/true, AUDIT_USER),
                SyscallResultIsOk());
    ASSERT_THAT(SendUserAuditMessage(sender_fd.get(), /*seq=*/2, "locked_sentinel",
                                     /*ack=*/true, AUDIT_USER_AVC),
                SyscallResultIsOk());

    bool saw_lock_change = false;
    bool saw_denied_enabled = false;
    bool saw_denied_rate = false;
    bool saw_user_msg = false;
    bool saw_sentinel = false;
    while (!saw_sentinel) {
      auto record = daemon->ReceiveRecord();
      ASSERT_THAT(record, SyscallResultIsOk());
      if (record->type == AUDIT_CONFIG_CHANGE) {
        if (record->payload.contains("audit_enabled=2 old=1") &&
            record->payload.contains("res=1")) {
          saw_lock_change = true;
        }
        if (record->payload.contains("audit_enabled=0 old=2") &&
            record->payload.contains("res=0")) {
          saw_denied_enabled = true;
        }
        if (record->payload.contains("audit_rate_limit=5 old=0") &&
            record->payload.contains("res=0")) {
          saw_denied_rate = true;
        }
      }
      if (record->type == AUDIT_USER && record->payload.contains("logged_while_locked")) {
        saw_user_msg = true;
      }
      if (record->type == AUDIT_USER_AVC && record->payload.contains("locked_sentinel")) {
        saw_sentinel = true;
      }
    }
    EXPECT_TRUE(saw_lock_change);
    EXPECT_TRUE(saw_denied_enabled);
    EXPECT_TRUE(saw_denied_rate);
    EXPECT_TRUE(saw_user_msg);
  }  // `ScopedAuditDaemon` detaches via `AUDIT_STATUS_PID = 0` while locked.

  auto after_detach = GetAuditStatus(sender_fd.get());
  ASSERT_THAT(after_detach, SyscallResultIsOk());
  EXPECT_EQ(after_detach->pid, 0u);
  EXPECT_EQ(after_detach->enabled, 2u);

  // A replacement audit daemon can still attach via `AUDIT_STATUS_PID` while locked.
  fbl::unique_fd replacement_fd = OpenNetlinkAuditSocket();
  ASSERT_TRUE(replacement_fd.is_valid());
  auto replacement = ScopedAuditDaemon::Register(replacement_fd.get());
  ASSERT_THAT(replacement, SyscallResultIsOk());

  auto after_reattach = GetAuditStatus(sender_fd.get());
  ASSERT_THAT(after_reattach, SyscallResultIsOk());
  EXPECT_EQ(after_reattach->pid, static_cast<uint32_t>(getpid()));
  EXPECT_EQ(after_reattach->enabled, 2u);
}

}  // namespace
