// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/performance/cpu_profiler/sampler.h"

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/task.h>
#include <lib/fit/defer.h>
#include <lib/zx/event.h>
#include <lib/zx/job.h>
#include <lib/zx/process.h>
#include <lib/zx/result.h>
#include <lib/zx/thread.h>
#include <lib/zx/time.h>
#include <zircon/errors.h>
#include <zircon/rights.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <atomic>
#include <barrier>
#include <cstddef>
#include <cstdint>
#include <map>
#include <optional>
#include <span>
#include <thread>
#include <tuple>
#include <unordered_map>
#include <unordered_set>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/lib/fxl/memory/ref_ptr.h"
#include "src/performance/cpu_profiler/stack_sampler.h"
#include "src/performance/cpu_profiler/targets.h"

namespace {

constexpr zx_rights_t kUnreadableInspectRights =
    ZX_RIGHT_DUPLICATE | ZX_RIGHT_INSPECT | ZX_RIGHT_GET_PROPERTY;
// zx_process_read_memory requires both ZX_RIGHT_READ and ZX_RIGHT_WRITE; omit
// ZX_RIGHT_GET_PROPERTY so HasProcessDebugAddr fails while elf_search succeeds.
constexpr zx_rights_t kReadableWithoutGetPropertyRights =
    ZX_RIGHT_DUPLICATE | ZX_RIGHT_INSPECT | ZX_RIGHT_READ | ZX_RIGHT_WRITE;
constexpr zx_signals_t kReleaseThreadSignal = ZX_USER_SIGNAL_0;

constexpr uint64_t kLongSamplePeriodNs = static_cast<uint64_t>(zx::sec(60).to_nsecs());

zx_koid_t GetKoid(const zx::object_base& object) {
  zx_info_handle_basic_t info;
  EXPECT_EQ(ZX_OK, object.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr));
  return info.koid;
}

// Exposes the protected parts of Sampler that we want to test.
class TestSampler : public profiler::Sampler {
 public:
  using Sampler::AddProcessesStartedSinceConfigure;
  using Sampler::AddThread;
  using Sampler::AddThreadsStartedSinceConfigure;
  using Sampler::ModuleCacheState;
  using Sampler::RunUntilModuleCachesDoneForTesting;
  using Sampler::Sampler;
  using Sampler::ScheduleCacheModules;
  profiler::TargetTree& targets() { return targets_; }
  const auto& contexts() const { return contexts_; }
  const auto& job_watchers() const { return job_watchers_; }
  const auto& process_watchers() const { return process_watchers_; }
  std::optional<ModuleCacheState> module_cache_state(zx_koid_t pid) const {
    auto it = module_cache_states_.find(pid);
    return it == module_cache_states_.end() ? std::nullopt : std::optional{it->second};
  }
};

using ModuleCacheState = TestSampler::ModuleCacheState;

class TestStackSampler : public profiler::StackSampler {
 public:
  using StackSampler::StackSampler;
  profiler::TargetTree& targets() { return targets_; }
  const auto& job_watchers() const { return job_watchers_; }
  const auto& process_watchers() const { return process_watchers_; }
};

// Builds a TestSampler targeting the current process with `full_process = false` so Start()
// schedules module caching without watching or sampling the test process.
zx::result<fxl::RefPtr<TestSampler>> MakeSelfSampler(
    async::Loop& loop, zx_rights_t rights,
    std::map<std::vector<std::byte>, profiler::Module> preloaded_modules = {}) {
  zx::process self;
  if (zx_status_t status = zx::process::self()->duplicate(rights, &self); status != ZX_OK) {
    return zx::error(status);
  }
  profiler::ProcessTarget target{
      std::move(self), GetKoid(*zx::process::self()), "self", {}, /*full_process=*/false};
  target.modules = std::move(preloaded_modules);
  profiler::TargetTree tree;
  if (zx::result res = tree.AddProcess(std::move(target)); res.is_error()) {
    return res.take_error();
  }
  return zx::ok(fxl::MakeRefCounted<TestSampler>(
      loop.dispatcher(), std::move(tree), std::vector<fuchsia_cpu_profiler::SamplingConfig>{}));
}

// Jobs and processes started in a target job after the target tree was populated must be added to
// it.
TEST(SamplerTest, AddsProcessesStartedSinceConfigure) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  // Tests aren't allowed to create processes, so model a target tree that was populated before this
  // process started: a target for our own job that doesn't know about any of its processes or
  // subjobs.
  zx::job job;
  ASSERT_EQ(ZX_OK, zx::job::default_job()->duplicate(ZX_RIGHT_SAME_RIGHTS, &job));
  const zx_koid_t job_koid = GetKoid(job);
  profiler::TargetTree tree;
  ASSERT_TRUE(
      tree.AddJob(profiler::JobTarget{std::move(job), job_koid, std::span<const zx_koid_t>{}})
          .is_ok());
  auto sampler = fxl::MakeRefCounted<TestSampler>(
      loop.dispatcher(), std::move(tree), std::vector<fuchsia_cpu_profiler::SamplingConfig>{});

  zx::job child_job, grandchild_job;
  ASSERT_EQ(ZX_OK, zx::job::create(*zx::job::default_job(), 0, &child_job));
  ASSERT_EQ(ZX_OK, zx::job::create(child_job, 0, &grandchild_job));
  const zx_koid_t child_job_koid = GetKoid(child_job);
  const zx_koid_t grandchild_job_koid = GetKoid(grandchild_job);

  const zx_koid_t pid = GetKoid(*zx::process::self());
  const std::vector<zx_koid_t> job_path{job_koid};
  EXPECT_TRUE(sampler->targets().GetProcess(job_path, pid).is_error());

  sampler->AddProcessesStartedSinceConfigure();
  zx::result<profiler::ProcessTarget*> target = sampler->targets().GetProcess(job_path, pid);
  ASSERT_TRUE(target.is_ok());
  // The process's threads come along with it.
  EXPECT_TRUE((*target)->threads.contains(GetKoid(*zx::thread::self())));

  // Nested subjobs created since configuration are also added with their ancestry.
  bool found_child = false;
  bool found_grandchild = false;
  ASSERT_TRUE(sampler->targets()
                  .ForEachJob([&](const profiler::JobTarget& j) {
                    if (j.job_id == child_job_koid) {
                      EXPECT_EQ(j.ancestry, (std::vector<zx_koid_t>{job_koid}));
                      found_child = true;
                    } else if (j.job_id == grandchild_job_koid) {
                      EXPECT_EQ(j.ancestry, (std::vector<zx_koid_t>{job_koid, child_job_koid}));
                      found_grandchild = true;
                    }
                    return zx::ok();
                  })
                  .is_ok());
  EXPECT_TRUE(found_child);
  EXPECT_TRUE(found_grandchild);

  // Doing it again is harmless.
  sampler->AddProcessesStartedSinceConfigure();
  EXPECT_TRUE(sampler->targets().GetProcess(job_path, pid).is_ok());
}

// Threads started in a target process after its target was created must be added to it.
TEST(SamplerTest, AddsThreadsStartedSinceConfigure) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  zx::process self;
  ASSERT_EQ(ZX_OK, zx::process::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &self));
  const zx_koid_t pid = GetKoid(self);

  zx::result<profiler::ProcessTarget> process_target =
      profiler::MakeProcessTargetWithoutModules(std::move(self));
  ASSERT_TRUE(process_target.is_ok());
  profiler::TargetTree tree;
  ASSERT_TRUE(tree.AddProcess(std::move(*process_target)).is_ok());
  auto sampler = fxl::MakeRefCounted<TestSampler>(
      loop.dispatcher(), std::move(tree), std::vector<fuchsia_cpu_profiler::SamplingConfig>{});

  zx_koid_t tid = ZX_KOID_INVALID;
  std::barrier sync_point(2);
  std::thread late_thread([&tid, &sync_point] {
    tid = GetKoid(*zx::thread::self());
    sync_point.arrive_and_wait();
    sync_point.arrive_and_wait();
  });
  sync_point.arrive_and_wait();

  const std::vector<zx_koid_t> job_path;
  zx::result<profiler::ProcessTarget*> target = sampler->targets().GetProcess(job_path, pid);
  ASSERT_TRUE(target.is_ok());
  EXPECT_FALSE((*target)->threads.contains(tid));

  sampler->AddThreadsStartedSinceConfigure(job_path, **target);
  EXPECT_TRUE((*target)->threads.contains(tid));

  sync_point.arrive_and_wait();
  late_thread.join();
}

// Sampler::Start must watch jobs, pick up subjobs, processes, and threads started since
// configuration, and schedule module caching.
TEST(SamplerTest, StartPicksUpTasksStartedSinceConfigure) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  zx::job job;
  ASSERT_EQ(ZX_OK, zx::job::default_job()->duplicate(ZX_RIGHT_SAME_RIGHTS, &job));
  const zx_koid_t job_koid = GetKoid(job);
  profiler::TargetTree tree;
  ASSERT_TRUE(
      tree.AddJob(profiler::JobTarget{std::move(job), job_koid, std::span<const zx_koid_t>{}})
          .is_ok());
  auto sampler = fxl::MakeRefCounted<TestSampler>(
      loop.dispatcher(), std::move(tree), std::vector<fuchsia_cpu_profiler::SamplingConfig>{});

  zx::job child_job;
  ASSERT_EQ(ZX_OK, zx::job::create(*zx::job::default_job(), 0, &child_job));
  const zx_koid_t child_job_koid = GetKoid(child_job);

  zx_koid_t tid = ZX_KOID_INVALID;
  std::barrier sync_point(2);
  std::thread late_thread([&tid, &sync_point] {
    tid = GetKoid(*zx::thread::self());
    sync_point.arrive_and_wait();
    sync_point.arrive_and_wait();
  });
  sync_point.arrive_and_wait();

  ASSERT_TRUE(sampler->Start(0).is_ok());
  sampler->RunUntilModuleCachesDoneForTesting(loop);
  ASSERT_TRUE(sampler->Stop().is_ok());

  const zx_koid_t pid = GetKoid(*zx::process::self());
  const std::vector<zx_koid_t> job_path{job_koid};
  zx::result<profiler::ProcessTarget*> target = sampler->targets().GetProcess(job_path, pid);
  ASSERT_TRUE(target.is_ok());
  EXPECT_TRUE((*target)->threads.contains(tid));
  EXPECT_TRUE(sampler->contexts().contains(pid));
  EXPECT_FALSE(sampler->contexts().at(pid).empty());

  bool found_child = false;
  ASSERT_TRUE(sampler->targets()
                  .ForEachJob([&](const profiler::JobTarget& j) {
                    if (j.job_id == child_job_koid) {
                      found_child = true;
                    }
                    return zx::ok();
                  })
                  .is_ok());
  EXPECT_TRUE(found_child);

  sync_point.arrive_and_wait();
  late_thread.join();
}

// ScheduleCacheModules must reuse modules collected at configuration time and must not insert an
// empty module map into `contexts_` if a process's modules cannot be read yet, so a later thread
// start can retry.
TEST(SamplerTest, CacheModulesReusesPreloadedAndRetriesWhenEmpty) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);

  // 1. A ProcessTarget with preloaded `modules` and `debug_addr_set == true` populates `contexts_`
  // without reading the process.
  constexpr zx_koid_t kPreloadedPid = 12345;
  profiler::ProcessTarget preloaded{zx::process{ZX_HANDLE_INVALID}, kPreloadedPid, "preloaded", {}};
  preloaded.modules[{std::byte{0xAB}}] =
      profiler::Module{.module_name = "preloaded.so", .vaddr = 0};
  preloaded.debug_addr_set = true;

  // 2. A process handle with ZX_RIGHT_DUPLICATE | ZX_RIGHT_INSPECT | ZX_RIGHT_GET_PROPERTY but
  // without ZX_RIGHT_READ makes GetProcessModules return zx::ok with an empty map (modeling a
  // newly created process before ELF modules are mapped).
  zx::process unreadable_self;
  ASSERT_EQ(ZX_OK, zx::process::self()->duplicate(kUnreadableInspectRights, &unreadable_self));
  const zx_koid_t self_pid = GetKoid(*zx::process::self());
  profiler::ProcessTarget empty_modules_target{std::move(unreadable_self), self_pid, "self", {}};

  profiler::TargetTree tree;
  ASSERT_TRUE(tree.AddProcess(std::move(preloaded)).is_ok());
  ASSERT_TRUE(tree.AddProcess(std::move(empty_modules_target)).is_ok());

  auto sampler = fxl::MakeRefCounted<TestSampler>(
      loop.dispatcher(), std::move(tree), std::vector<fuchsia_cpu_profiler::SamplingConfig>{});

  const std::vector<zx_koid_t> job_path;
  sampler->ScheduleCacheModules(job_path, kPreloadedPid);
  ASSERT_TRUE(sampler->contexts().contains(kPreloadedPid));
  EXPECT_EQ(sampler->contexts().at(kPreloadedPid).size(), 1u);
  EXPECT_EQ(sampler->module_cache_state(kPreloadedPid), TestSampler::ModuleCacheState::kComplete);

  // ScheduleCacheModules on the unreadable handle returns an empty map and must not insert into
  // `contexts_`.
  sampler->ScheduleCacheModules(job_path, self_pid);
  sampler->RunUntilModuleCachesDoneForTesting(loop);
  EXPECT_FALSE(sampler->contexts().contains(self_pid));

  // Once the process's memory is readable, a subsequent thread start schedules module caching again
  // and populates `contexts_`.
  zx::result<profiler::ProcessTarget*> self_ptr = sampler->targets().GetProcess(job_path, self_pid);
  ASSERT_TRUE(self_ptr.is_ok());
  ASSERT_EQ(ZX_OK, zx::process::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &(*self_ptr)->handle));

  zx::thread self_thread;
  ASSERT_EQ(ZX_OK, zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &self_thread));
  sampler->AddThread(job_path, self_pid, GetKoid(self_thread), std::move(self_thread));
  sampler->RunUntilModuleCachesDoneForTesting(loop);
  ASSERT_TRUE(sampler->contexts().contains(self_pid));
  EXPECT_FALSE(sampler->contexts().at(self_pid).empty());
}

// GetContexts must not read process memory on the dispatcher: it delivers the modules of the target
// processes from a dispatcher task once the background scan completes.
TEST(SamplerTest, GetContextsDeliversModulesAsynchronously) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  zx::process self;
  ASSERT_EQ(ZX_OK, zx::process::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &self));
  const zx_koid_t self_pid = GetKoid(self);
  profiler::TargetTree tree;
  ASSERT_TRUE(
      tree.AddProcess(profiler::ProcessTarget{std::move(self), self_pid, "self", {}}).is_ok());
  auto sampler = fxl::MakeRefCounted<TestSampler>(
      loop.dispatcher(), std::move(tree), std::vector<fuchsia_cpu_profiler::SamplingConfig>{});

  std::optional<zx::result<profiler::SymbolizationContext>> result;
  sampler->GetContexts([&result](zx::result<profiler::SymbolizationContext> contexts) {
    result = std::move(contexts);
  });
  EXPECT_FALSE(result.has_value());

  // Only one call may be outstanding at a time.
  std::optional<zx::result<profiler::SymbolizationContext>> second_result;
  sampler->GetContexts([&second_result](zx::result<profiler::SymbolizationContext> contexts) {
    second_result = std::move(contexts);
  });
  ASSERT_TRUE(second_result.has_value());
  EXPECT_EQ(second_result->status_value(), ZX_ERR_BAD_STATE);

  sampler->RunUntilModuleCachesDoneForTesting(loop);
  ASSERT_TRUE(result.has_value());
  ASSERT_TRUE(result->is_ok());
  ASSERT_TRUE((*result)->process_contexts.contains(self_pid));
  EXPECT_FALSE((*result)->process_contexts.at(self_pid).empty());
}

// GetChildrenTids must grow its buffer when a process has more than 64 threads.
TEST(SamplerTest, GetChildrenTidsOverInitialBufferSize) {
  constexpr size_t kNumExtraThreads = 70;
  std::barrier sync_point(kNumExtraThreads + 1);
  std::vector<std::thread> threads;
  std::vector<zx_koid_t> expected_tids(kNumExtraThreads);
  threads.reserve(kNumExtraThreads);
  for (size_t i = 0; i < kNumExtraThreads; ++i) {
    threads.emplace_back([&, i] {
      expected_tids[i] = GetKoid(*zx::thread::self());
      sync_point.arrive_and_wait();
      sync_point.arrive_and_wait();
    });
  }
  sync_point.arrive_and_wait();

  zx::result<std::vector<zx_koid_t>> tids = profiler::GetChildrenTids(*zx::process::self());
  sync_point.arrive_and_wait();
  for (std::thread& t : threads) {
    t.join();
  }

  ASSERT_TRUE(tids.is_ok());
  EXPECT_GT(tids->size(), kNumExtraThreads);
  std::unordered_set<zx_koid_t> tid_set(tids->begin(), tids->end());
  for (zx_koid_t expected : expected_tids) {
    EXPECT_TRUE(tid_set.contains(expected));
  }
}

// When a ProcessTarget only holds explicitly targeted threads (`full_process == false`),
// Sampler::Start must not watch the process or add its other threads.
TEST(SamplerTest, StartDoesNotAddOtherThreadsForThreadOnlyTarget) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  zx::process self;
  ASSERT_EQ(ZX_OK, zx::process::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &self));
  const zx_koid_t pid = GetKoid(self);

  zx::result<profiler::ProcessTarget> process_target =
      profiler::MakeProcessTargetWithoutModules(std::move(self), /*full_process=*/false);
  ASSERT_TRUE(process_target.is_ok());
  EXPECT_TRUE(process_target->threads.empty());

  profiler::TargetTree tree;
  ASSERT_TRUE(tree.AddProcess(std::move(*process_target)).is_ok());
  auto sampler = fxl::MakeRefCounted<TestSampler>(
      loop.dispatcher(), std::move(tree), std::vector<fuchsia_cpu_profiler::SamplingConfig>{});

  ASSERT_TRUE(sampler->Start(0).is_ok());
  ASSERT_TRUE(sampler->Stop().is_ok());

  EXPECT_TRUE(sampler->process_watchers().empty());
  zx::result<profiler::ProcessTarget*> target =
      sampler->targets().GetProcess(std::span<const zx_koid_t>{}, pid);
  ASSERT_TRUE(target.is_ok());
  EXPECT_TRUE((*target)->threads.empty());
}

// Verify AddTarget before Start() stages the job in `targets_` without attaching watchers or
// caching modules, Start() then watches and caches it, and Stop() drops all watchers.
TEST(SamplerTest, AddTargetBeforeStartStagesWithoutWatching) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  auto sampler =
      fxl::MakeRefCounted<TestSampler>(loop.dispatcher(), profiler::TargetTree{},
                                       std::vector<fuchsia_cpu_profiler::SamplingConfig>{});

  zx::job job;
  ASSERT_EQ(ZX_OK, zx::job::default_job()->duplicate(ZX_RIGHT_SAME_RIGHTS, &job));
  const zx_koid_t job_koid = GetKoid(job);
  const zx_koid_t self_pid = GetKoid(*zx::process::self());

  ASSERT_TRUE(
      sampler
          ->AddTarget(profiler::JobTarget{std::move(job), job_koid, std::span<const zx_koid_t>{}})
          .is_ok());
  EXPECT_TRUE(sampler->targets().GetJob(job_koid).is_ok());
  EXPECT_TRUE(sampler->job_watchers().empty());
  EXPECT_TRUE(sampler->process_watchers().empty());
  EXPECT_TRUE(sampler->contexts().empty());

  ASSERT_TRUE(sampler->Start(0).is_ok());
  EXPECT_TRUE(sampler->job_watchers().contains(job_koid));
  EXPECT_TRUE(sampler->process_watchers().contains(self_pid));
  sampler->RunUntilModuleCachesDoneForTesting(loop);
  ASSERT_TRUE(sampler->contexts().contains(self_pid));
  EXPECT_FALSE(sampler->contexts().at(self_pid).empty());

  ASSERT_TRUE(sampler->Stop().is_ok());
  EXPECT_TRUE(sampler->job_watchers().empty());
  EXPECT_TRUE(sampler->process_watchers().empty());
}

// Verify AddTarget called after Start() watches the job subtree, discovers subjobs and processes
// already in the job, attaches a working ProcessWatcher that observes newly spawned threads, and
// caches modules.
TEST(SamplerTest, AddTargetAfterStartWatchesDiscoversAndCaches) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  std::vector<fuchsia_cpu_profiler::SamplingConfig> configs{
      fuchsia_cpu_profiler::SamplingConfig{{.period = kLongSamplePeriodNs}}};
  auto sampler = fxl::MakeRefCounted<TestSampler>(loop.dispatcher(), profiler::TargetTree{},
                                                  std::move(configs));
  ASSERT_TRUE(sampler->Start(0).is_ok());

  zx::job child_job;
  ASSERT_EQ(ZX_OK, zx::job::create(*zx::job::default_job(), 0, &child_job));
  const zx_koid_t child_job_koid = GetKoid(child_job);

  zx::job job;
  ASSERT_EQ(ZX_OK, zx::job::default_job()->duplicate(ZX_RIGHT_SAME_RIGHTS, &job));
  const zx_koid_t job_koid = GetKoid(job);
  const std::vector<zx_koid_t> job_path{job_koid};
  const zx_koid_t self_pid = GetKoid(*zx::process::self());

  ASSERT_TRUE(
      sampler
          ->AddTarget(profiler::JobTarget{std::move(job), job_koid, std::span<const zx_koid_t>{}})
          .is_ok());
  EXPECT_TRUE(sampler->job_watchers().contains(job_koid));
  EXPECT_TRUE(sampler->job_watchers().contains(child_job_koid));
  EXPECT_TRUE(sampler->process_watchers().contains(self_pid));

  zx::result<profiler::ProcessTarget*> self_target =
      sampler->targets().GetProcess(job_path, self_pid);
  ASSERT_TRUE(self_target.is_ok());

  // Spawn a real thread to confirm the ProcessWatcher receives ZX_EXCP_THREAD_STARTING.
  // Relaxed ordering suffices: child_tid carries only the koid and synchronizes no other memory.
  zx::event release_thread;
  ASSERT_EQ(ZX_OK, zx::event::create(0, &release_thread));
  std::atomic<zx_koid_t> child_tid = ZX_KOID_INVALID;
  std::thread child_thread([&] {
    child_tid.store(GetKoid(*zx::thread::self()), std::memory_order_relaxed);
    async::PostTask(loop.dispatcher(), [] {});
    release_thread.wait_one(kReleaseThreadSignal, zx::time::infinite(), nullptr);
  });
  auto cleanup = fit::defer([&] {
    std::ignore = sampler->Stop();
    release_thread.signal(0, kReleaseThreadSignal);
    if (child_thread.joinable()) {
      child_thread.join();
    }
  });

  const zx::time deadline = zx::deadline_after(zx::sec(10));
  while (true) {
    const zx_koid_t tid = child_tid.load(std::memory_order_relaxed);
    if (tid != ZX_KOID_INVALID && (*self_target)->threads.contains(tid)) {
      break;
    }
    zx_status_t status = loop.Run(deadline, /*once=*/true);
    if (status != ZX_OK) {
      ADD_FAILURE() << "Timed out waiting for ProcessWatcher to observe spawned thread: "
                    << zx_status_get_string(status);
      break;
    }
  }
  const zx_koid_t observed_tid = child_tid.load(std::memory_order_relaxed);
  ASSERT_NE(observed_tid, ZX_KOID_INVALID);
  EXPECT_TRUE((*self_target)->threads.contains(observed_tid));

  sampler->RunUntilModuleCachesDoneForTesting(loop);
  ASSERT_TRUE(sampler->contexts().contains(self_pid));
  EXPECT_FALSE(sampler->contexts().at(self_pid).empty());

  ASSERT_TRUE(sampler->Stop().is_ok());
  EXPECT_TRUE(sampler->job_watchers().empty());
  EXPECT_TRUE(sampler->process_watchers().empty());
}

// Verify AddTarget skips adding a duplicate ProcessTarget when a process in the added job is
// already being watched under another target path.
TEST(SamplerTest, AddTargetDeduplicatesAlreadyWatchedProcess) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  zx::process self;
  ASSERT_EQ(ZX_OK, zx::process::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &self));
  const zx_koid_t self_pid = GetKoid(self);

  zx::result<profiler::ProcessTarget> process_target =
      profiler::MakeProcessTargetWithoutModules(std::move(self));
  ASSERT_TRUE(process_target.is_ok());
  profiler::TargetTree tree;
  ASSERT_TRUE(tree.AddProcess(std::move(*process_target)).is_ok());

  auto sampler = fxl::MakeRefCounted<TestSampler>(
      loop.dispatcher(), std::move(tree), std::vector<fuchsia_cpu_profiler::SamplingConfig>{});
  ASSERT_TRUE(sampler->Start(0).is_ok());
  ASSERT_TRUE(sampler->process_watchers().contains(self_pid));

  zx::job job;
  ASSERT_EQ(ZX_OK, zx::job::default_job()->duplicate(ZX_RIGHT_SAME_RIGHTS, &job));
  const zx_koid_t job_koid = GetKoid(job);
  ASSERT_TRUE(
      sampler
          ->AddTarget(profiler::JobTarget{std::move(job), job_koid, std::span<const zx_koid_t>{}})
          .is_ok());

  EXPECT_TRUE(sampler->job_watchers().contains(job_koid));
  EXPECT_TRUE(sampler->targets().GetProcess(std::span<const zx_koid_t>{}, self_pid).is_ok());
  EXPECT_TRUE(sampler->targets().GetProcess(std::vector<zx_koid_t>{job_koid}, self_pid).is_error());

  ASSERT_TRUE(sampler->Stop().is_ok());
}

// Verify StackSampler populates cached_mappings when a target is added after Start(), drops
// watchers on Stop(), and preserves sample_task_.Cancel() status propagation.
TEST(SamplerTest, StackSamplerAddTargetAfterStartRefreshesMappingsAndStopDropsWatchers) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  std::vector<fuchsia_cpu_profiler::SamplingConfig> configs{
      fuchsia_cpu_profiler::SamplingConfig{{.period = kLongSamplePeriodNs}}};
  auto sampler = fxl::MakeRefCounted<TestStackSampler>(loop.dispatcher(), profiler::TargetTree{},
                                                       std::move(configs));
  ASSERT_TRUE(sampler->Start(0).is_ok());

  zx::job job;
  ASSERT_EQ(ZX_OK, zx::job::default_job()->duplicate(ZX_RIGHT_SAME_RIGHTS, &job));
  const zx_koid_t job_koid = GetKoid(job);

  zx::process self;
  ASSERT_EQ(ZX_OK, zx::process::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &self));
  const zx_koid_t self_pid = GetKoid(self);
  zx::result<profiler::ProcessTarget> process_target =
      profiler::MakeProcessTargetWithoutModules(std::move(self));
  ASSERT_TRUE(process_target.is_ok());
  ASSERT_TRUE(process_target->cached_mappings.empty());

  std::unordered_map<zx_koid_t, profiler::ProcessTarget> processes;
  processes.emplace(self_pid, std::move(*process_target));
  profiler::JobTarget job_target{
      std::move(job), job_koid, std::move(processes), {}, std::span<const zx_koid_t>{}};

  ASSERT_TRUE(sampler->AddTarget(std::move(job_target)).is_ok());
  zx::result<profiler::ProcessTarget*> added_process =
      sampler->targets().GetProcess(std::vector<zx_koid_t>{job_koid}, self_pid);
  ASSERT_TRUE(added_process.is_ok());
  EXPECT_FALSE((*added_process)->cached_mappings.empty());
  EXPECT_TRUE(sampler->job_watchers().contains(job_koid));
  EXPECT_TRUE(sampler->process_watchers().contains(self_pid));

  ASSERT_TRUE(sampler->Stop().is_ok());
  EXPECT_TRUE(sampler->job_watchers().empty());
  EXPECT_TRUE(sampler->process_watchers().empty());

  // A second Stop() propagates ZX_ERR_NOT_FOUND from sample_task_.Cancel().
  zx::result<> second_stop = sampler->Stop();
  ASSERT_TRUE(second_stop.is_error());
  EXPECT_EQ(second_stop.status_value(), ZX_ERR_NOT_FOUND);
}

// Verify preloaded modules captured with debug_addr_set == false are merged without mutating
// ProcessTarget::modules and that Sampler rescans the live process and reaches kComplete.
TEST(SamplerTest, CacheModulesRescansPreloadedWhenDebugAddrUnset) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  const zx_koid_t self_pid = GetKoid(*zx::process::self());
  const std::vector<std::byte> kBootstrapBuildId{std::byte{0x01}};
  zx::result sampler = MakeSelfSampler(
      loop, ZX_RIGHT_SAME_RIGHTS,
      {{kBootstrapBuildId, profiler::Module{.module_name = "ld.so.1", .vaddr = 0x1000}}});
  ASSERT_TRUE(sampler.is_ok());

  ASSERT_TRUE((*sampler)->Start(0).is_ok());
  (*sampler)->RunUntilModuleCachesDoneForTesting(loop);

  EXPECT_EQ((*sampler)->module_cache_state(self_pid), ModuleCacheState::kComplete);
  ASSERT_TRUE((*sampler)->contexts().contains(self_pid));
  EXPECT_TRUE((*sampler)->contexts().at(self_pid).contains(kBootstrapBuildId));
  EXPECT_GT((*sampler)->contexts().at(self_pid).size(), size_t{1});
  zx::result<profiler::ProcessTarget*> self_ptr = (*sampler)->targets().GetProcess({}, self_pid);
  ASSERT_TRUE(self_ptr.is_ok());
  EXPECT_TRUE((*self_ptr)->modules.contains(kBootstrapBuildId));
}

// Verify that when reading ZX_PROP_PROCESS_DEBUG_ADDR fails (missing ZX_RIGHT_GET_PROPERTY),
// Sampler keeps the modules it read and enters kIncomplete immediately.
TEST(SamplerTest, CacheModulesMarksIncompleteWhenHandleLacksGetProperty) {
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  const zx_koid_t self_pid = GetKoid(*zx::process::self());
  zx::result sampler = MakeSelfSampler(loop, kReadableWithoutGetPropertyRights);
  ASSERT_TRUE(sampler.is_ok());

  ASSERT_TRUE((*sampler)->Start(0).is_ok());
  (*sampler)->RunUntilModuleCachesDoneForTesting(loop);

  EXPECT_EQ((*sampler)->module_cache_state(self_pid), ModuleCacheState::kIncomplete);
  ASSERT_TRUE((*sampler)->contexts().contains(self_pid));
  EXPECT_FALSE((*sampler)->contexts().at(self_pid).empty());
}

}  // namespace
