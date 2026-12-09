// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_DEBUG_AGENT_JOB_EXCEPTION_CHANNEL_TYPE_H_
#define SRC_DEVELOPER_DEBUG_DEBUG_AGENT_JOB_EXCEPTION_CHANNEL_TYPE_H_

namespace debug_agent {

// Specifies which exception channel on a job to claim when configuring a JobHandle attach
// via JobHandle::AttachConfig.
enum class JobExceptionChannelType {
  // Requests the "normal" exclusive job exception channel, which reports second-chance exceptions
  // that are not handled by any of the job's children. Kept on JobHandle for explicit/low-level
  // channel tests; DebuggedJob::Init uses kDebugger for both kWeak and kStrong attaches.
  kException,
  // Requests the non-exclusive "JobDebugger" exception channel, which registers for process
  // starting and process name-changed notifications. Under RFC-0281, architectural and policy
  // exceptions also arrive on job debugger channels, and ZirconJobHandle and MockJobHandle forward
  // them to OnUnhandledException when JobHandle::AttachConfig::catch_exceptions is true or leave
  // them at default TRY_NEXT otherwise. There may be many instances of this type of channel; see
  // https://fuchsia.dev/fuchsia-src/concepts/kernel/exceptions#exception_types. Used by
  // DebuggedJob::Init for both debug_ipc::AttachConfig::Priority::kWeak and kStrong.
  kDebugger,
  // Does not request an exception channel on the job at all. Used when job monitoring is disabled
  // or for a job attach configuration with debug_ipc::AttachConfig::Priority::kMinimal.
  kNone,
};

}  // namespace debug_agent

#endif  // SRC_DEVELOPER_DEBUG_DEBUG_AGENT_JOB_EXCEPTION_CHANNEL_TYPE_H_
