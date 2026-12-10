// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/client/zxdump_loader.h"

#include <fstream>
#include <optional>
#include <string>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/developer/debug/zxdb/common/scoped_temp_file.h"

namespace zxdb {

namespace {

debug_ipc::ProcessTreeRecord Process(uint64_t koid) {
  debug_ipc::ProcessTreeRecord record;
  record.type = debug_ipc::TaskType::kProcess;
  record.koid = koid;
  return record;
}

debug_ipc::ProcessTreeRecord Job(uint64_t koid, std::vector<debug_ipc::ProcessTreeRecord> kids) {
  debug_ipc::ProcessTreeRecord record;
  record.type = debug_ipc::TaskType::kJob;
  record.koid = koid;
  record.children = std::move(kids);
  return record;
}

TEST(ZxdumpLoader, DefaultAttachKoid) {
  // A single process dump: the fake root job holds one process.
  EXPECT_EQ(std::optional<uint64_t>(1234), DefaultAttachKoid(Job(0, {Process(1234)})));

  // A job archive: a real root job, even with one process.
  EXPECT_EQ(std::nullopt, DefaultAttachKoid(Job(10, {Process(1234)})));
  EXPECT_EQ(std::nullopt, DefaultAttachKoid(Job(10, {Process(1), Process(2)})));

  // Several roots under the fake root job.
  EXPECT_EQ(std::nullopt, DefaultAttachKoid(Job(0, {Process(1), Process(2)})));
  EXPECT_EQ(std::nullopt, DefaultAttachKoid(Job(0, {Job(5, {Process(1)})})));

  // Nothing, or an invalid koid.
  EXPECT_EQ(std::nullopt, DefaultAttachKoid(Job(0, {})));
  EXPECT_EQ(std::nullopt, DefaultAttachKoid(Job(0, {Process(0)})));
  EXPECT_EQ(std::nullopt, DefaultAttachKoid(Process(1)));
}

TEST(ZxdumpLoader, OpenFailures) {
  ScopedTempFile bad_core;
  EXPECT_TRUE(OpenDump(bad_core.name() + ".missing").has_error());

  // ELF core magic but no valid contents.
  std::string core(64, '\0');
  core[0] = 0x7f;
  core[1] = 'E';
  core[2] = 'L';
  core[3] = 'F';
  core[5] = 1;
  core[16] = 4;
  std::ofstream(bad_core.name(), std::ios::binary | std::ios::trunc) << core;
  EXPECT_TRUE(OpenDump(bad_core.name()).has_error());
}

}  // namespace
}  // namespace zxdb
