// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/zircon_utils.h"

#include <lib/zx/job.h>
#include <lib/zx/process.h>
#include <lib/zx/thread.h>
#include <zircon/syscalls/object.h>

#include <algorithm>
#include <cstdint>
#include <cstring>
#include <vector>

#include <gtest/gtest.h>

namespace debug_agent::zircon {
namespace {

// Mirrors USER_ASPACE_BASE across supported architectures for FindSharedAspace fixtures.
constexpr uint64_t kUserAspaceBase = 0x0000000000200000UL;

zx_info_maps_t MakeAspaceEntry(uint64_t base, uint64_t size) {
  zx_info_maps_t entry = {};
  entry.type = ZX_INFO_MAPS_TYPE_ASPACE;
  entry.base = base;
  entry.size = size;
  return entry;
}

zx_info_maps_t MakeMappingEntry(uint64_t base, uint64_t size) {
  zx_info_maps_t entry = {};
  entry.type = ZX_INFO_MAPS_TYPE_MAPPING;
  entry.base = base;
  entry.size = size;
  return entry;
}

TEST(ZirconUtilsTest, GetObjectKoidAndKoidForObject) {
  zx::result<zx_koid_t> self_koid = GetObjectKoid(*zx::process::self());
  ASSERT_TRUE(self_koid.is_ok()) << self_koid.status_string();
  EXPECT_NE(*self_koid, ZX_KOID_INVALID);
  EXPECT_EQ(KoidForObject(*zx::process::self()), *self_koid);

  zx::process invalid;
  zx::result<zx_koid_t> invalid_koid = GetObjectKoid(invalid);
  EXPECT_EQ(invalid_koid.status_value(), ZX_ERR_BAD_HANDLE);
  EXPECT_EQ(KoidForObject(invalid), ZX_KOID_INVALID);
}

TEST(ZirconUtilsTest, NameForObject) {
  zx::job job;
  ASSERT_EQ(zx::job::create(*zx::job::default_job(), 0, &job), ZX_OK);
  constexpr char kJobName[] = "zircon_utils_test_job";
  ASSERT_EQ(job.set_property(ZX_PROP_NAME, kJobName, strlen(kJobName)), ZX_OK);
  EXPECT_EQ(NameForObject(job), kJobName);

  zx::job invalid;
  EXPECT_TRUE(NameForObject(invalid).empty());
}

TEST(ZirconUtilsTest, GetInfoVectorAndChildKoids) {
  zx::job parent;
  ASSERT_EQ(zx::job::create(*zx::job::default_job(), 0, &parent), ZX_OK);

  zx::result<std::vector<zx_koid_t>> empty_children =
      GetInfoVector<zx_koid_t>(parent, ZX_INFO_JOB_CHILDREN);
  ASSERT_TRUE(empty_children.is_ok()) << empty_children.status_string();
  EXPECT_TRUE(empty_children->empty());
  EXPECT_TRUE(GetChildKoids(parent, ZX_INFO_JOB_CHILDREN).empty());
  EXPECT_TRUE(GetChildJobs(parent).empty());

  zx::job child1;
  zx::job child2;
  ASSERT_EQ(zx::job::create(parent, 0, &child1), ZX_OK);
  ASSERT_EQ(zx::job::create(parent, 0, &child2), ZX_OK);
  const zx_koid_t koid1 = KoidForObject(child1);
  const zx_koid_t koid2 = KoidForObject(child2);

  zx::result<std::vector<zx_koid_t>> info_koids =
      GetInfoVector<zx_koid_t>(parent, ZX_INFO_JOB_CHILDREN);
  ASSERT_TRUE(info_koids.is_ok()) << info_koids.status_string();
  EXPECT_EQ(info_koids->size(), 2u);
  EXPECT_NE(std::ranges::find(*info_koids, koid1), info_koids->end());
  EXPECT_NE(std::ranges::find(*info_koids, koid2), info_koids->end());

  std::vector<zx_koid_t> child_koids = GetChildKoids(parent, ZX_INFO_JOB_CHILDREN);
  EXPECT_EQ(child_koids, *info_koids);

  std::vector<zx::job> child_jobs = GetChildJobs(parent);
  ASSERT_EQ(child_jobs.size(), 2u);

  zx::result<std::vector<zx_koid_t>> self_threads =
      GetInfoVector<zx_koid_t>(*zx::process::self(), ZX_INFO_PROCESS_THREADS);
  ASSERT_TRUE(self_threads.is_ok()) << self_threads.status_string();
  const zx_koid_t self_tid = KoidForObject(*zx::thread::self());
  EXPECT_NE(std::ranges::find(*self_threads, self_tid), self_threads->end());

  zx::job invalid;
  zx::result<std::vector<zx_koid_t>> bad_result =
      GetInfoVector<zx_koid_t>(invalid, ZX_INFO_JOB_CHILDREN);
  EXPECT_EQ(bad_result.status_value(), ZX_ERR_BAD_HANDLE);
  EXPECT_TRUE(GetChildKoids(invalid, ZX_INFO_JOB_CHILDREN).empty());
}

TEST(ZirconUtilsTest, FindSharedAspace) {
  EXPECT_EQ(FindSharedAspace({}).shared_map, nullptr);

  const zx_info_maps_t normal_maps[] = {
      MakeAspaceEntry(kUserAspaceBase, 0x1000000),
      MakeMappingEntry(kUserAspaceBase + 0x1000, 0x1000),
  };
  SharedAspaceInfo normal_info = FindSharedAspace(normal_maps);
  EXPECT_EQ(normal_info.shared_map, nullptr);
  EXPECT_FALSE(normal_info.is_owner);

  const zx_info_maps_t owner_maps[] = {
      MakeAspaceEntry(kUserAspaceBase + 0x1000000, 0x2000000),
      MakeMappingEntry(kUserAspaceBase + 0x1001000, 0x1000),
  };
  SharedAspaceInfo owner_info = FindSharedAspace(owner_maps);
  EXPECT_EQ(owner_info.shared_map, &owner_maps[0]);
  EXPECT_TRUE(owner_info.is_owner);

  const zx_info_maps_t child_maps_shared_second[] = {
      MakeAspaceEntry(kUserAspaceBase, 0x1000000),
      MakeMappingEntry(kUserAspaceBase + 0x1000, 0x1000),
      MakeAspaceEntry(kUserAspaceBase + 0x2000000, 0x2000000),
  };
  SharedAspaceInfo child_info = FindSharedAspace(child_maps_shared_second);
  EXPECT_EQ(child_info.shared_map, &child_maps_shared_second[2]);
  EXPECT_FALSE(child_info.is_owner);

  const zx_info_maps_t child_maps_shared_first[] = {
      MakeAspaceEntry(kUserAspaceBase + 0x2000000, 0x2000000),
      MakeAspaceEntry(kUserAspaceBase, 0x1000000),
  };
  SharedAspaceInfo child_info_first = FindSharedAspace(child_maps_shared_first);
  EXPECT_EQ(child_info_first.shared_map, &child_maps_shared_first[0]);
  EXPECT_FALSE(child_info_first.is_owner);

  const zx_info_maps_t no_shared_two_low[] = {
      MakeAspaceEntry(0x1000, 0x1000),
      MakeAspaceEntry(kUserAspaceBase, 0x1000),
  };
  SharedAspaceInfo low_info = FindSharedAspace(no_shared_two_low);
  EXPECT_EQ(low_info.shared_map, nullptr);
  EXPECT_FALSE(low_info.is_owner);
}

}  // namespace
}  // namespace debug_agent::zircon
