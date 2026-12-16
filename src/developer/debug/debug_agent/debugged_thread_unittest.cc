// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/debugged_thread.h"

#include <array>
#include <cstring>
#include <memory>
#include <vector>

#include <gtest/gtest.h>

#include "src/developer/debug/debug_agent/arch.h"
#include "src/developer/debug/debug_agent/debugged_process.h"
#include "src/developer/debug/debug_agent/mock_debug_agent_harness.h"
#include "src/developer/debug/debug_agent/mock_exception_handle.h"
#include "src/developer/debug/debug_agent/mock_process.h"
#include "src/developer/debug/debug_agent/mock_process_handle.h"
#include "src/developer/debug/debug_agent/mock_thread.h"
#include "src/developer/debug/debug_agent/mock_thread_handle.h"
#include "src/developer/debug/debug_agent/remote_api.h"
#include "src/developer/debug/ipc/protocol.h"
#include "src/developer/debug/ipc/records.h"
#include "src/developer/debug/shared/register_info.h"

namespace debug_agent {

using namespace debug_ipc;

namespace {

struct ThreadTestHarness {
  static constexpr zx_koid_t kProcessKoid = 0x8723456;
  static constexpr zx_koid_t kThreadKoid = 0x8723457;

  MockDebugAgentHarness harness;
  MockProcess* process = harness.AddProcess(kProcessKoid);
  MockThread* thread = process->AddThread(kThreadKoid);
};

void SetGlobalExceptionStrategy(RemoteAPI* remote_api, debug_ipc::ExceptionType type,
                                debug_ipc::ExceptionStrategy strategy) {
  const debug_ipc::UpdateGlobalSettingsRequest request = {
      .exception_strategies = {{.type = type, .value = strategy}},
  };
  debug_ipc::UpdateGlobalSettingsReply reply;
  remote_api->OnUpdateGlobalSettings(request, &reply);
  ASSERT_TRUE(reply.status.ok());
}

std::shared_ptr<MockExceptionHandle::TrackedState> DeliverHardcodedSoftwareBreakpoint(
    MockProcess* process, MockThread* thread, uint64_t breakpoint_address) {
  std::vector<uint8_t> break_bytes(arch::kBreakInstructionSize);
  std::memcpy(break_bytes.data(), &arch::kBreakInstruction, arch::kBreakInstructionSize);
  process->mock_process_handle().mock_memory().AddMemory(breakpoint_address, break_bytes);

  GeneralRegisters regs;
  regs.set_ip(breakpoint_address + arch::kExceptionOffsetForSoftwareBreakpoint);
  thread->mock_thread_handle().SetGeneralRegisters(regs);

  auto [exception, state] =
      MockExceptionHandle::CreateTracked(debug_ipc::ExceptionType::kSoftwareBreakpoint);
  thread->OnException(std::move(exception));
  return state;
}

TEST(DebuggedThread, Resume) {
  MockDebugAgentHarness harness;

  constexpr zx_koid_t kProcessKoid = 0x8723456;
  MockProcess process(harness.debug_agent(), kProcessKoid);

  constexpr zx_koid_t kThreadKoid = 0x8723457;
  MockThread* thread = process.AddThread(kThreadKoid);
  EXPECT_FALSE(thread->in_exception());

  ExceptionHandle::Resolution resolution = ExceptionHandle::Resolution::kTryNext;
  debug_ipc::ExceptionStrategy exception_strategy = debug_ipc::ExceptionStrategy::kNone;
  auto exception = std::make_unique<MockExceptionHandle>(
      [&resolution](ExceptionHandle::Resolution new_res) { resolution = new_res; },
      [&exception_strategy](debug_ipc::ExceptionStrategy new_strategy) {
        exception_strategy = new_strategy;
      });
  thread->set_exception_handle(std::move(exception));
  EXPECT_TRUE(thread->in_exception());
  thread->ClientResume(
      debug_ipc::ResumeRequest{.how = debug_ipc::ResumeRequest::How::kResolveAndContinue});
  EXPECT_FALSE(thread->in_exception());
  EXPECT_EQ(resolution, ExceptionHandle::Resolution::kHandled);
  EXPECT_EQ(exception_strategy, debug_ipc::ExceptionStrategy::kNone);

  resolution = ExceptionHandle::Resolution::kTryNext;
  exception_strategy = debug_ipc::ExceptionStrategy::kNone;
  exception = std::make_unique<MockExceptionHandle>(
      [&resolution](ExceptionHandle::Resolution new_res) { resolution = new_res; },
      [&exception_strategy](debug_ipc::ExceptionStrategy new_strategy) {
        exception_strategy = new_strategy;
      });
  thread->set_exception_handle(std::move(exception));
  EXPECT_TRUE(thread->in_exception());
  thread->ClientResume(
      debug_ipc::ResumeRequest{.how = debug_ipc::ResumeRequest::How::kForwardAndContinue});
  EXPECT_FALSE(thread->in_exception());
  EXPECT_EQ(resolution, ExceptionHandle::Resolution::kTryNext);
  EXPECT_EQ(exception_strategy, debug_ipc::ExceptionStrategy::kSecondChance);
}

TEST(DebuggedThread, SingleStepForwardsException) {
  MockDebugAgentHarness harness;

  constexpr zx_koid_t kProcessKoid = 0x8723456;
  MockProcess process(harness.debug_agent(), kProcessKoid);

  constexpr zx_koid_t kThreadKoid = 0x8723457;
  MockThread* thread = process.AddThread(kThreadKoid);
  EXPECT_FALSE(thread->in_exception());

  // Set an exception.
  auto resolution = ExceptionHandle::Resolution::kTryNext;
  auto exception_strategy = debug_ipc::ExceptionStrategy::kNone;
  auto exception = std::make_unique<MockExceptionHandle>(
      [&resolution](ExceptionHandle::Resolution new_res) { resolution = new_res; },
      [&exception_strategy](debug_ipc::ExceptionStrategy new_strategy) {
        exception_strategy = new_strategy;
      });
  exception->set_type(debug_ipc::ExceptionType::kUndefinedInstruction);
  exception->SetStrategy(debug_ipc::ExceptionStrategy::kFirstChance);

  thread->OnException(std::move(exception));

  // We shouldn't release the exception.
  EXPECT_TRUE(thread->in_exception());
  EXPECT_EQ(thread->exception_handle()->GetType(thread->thread_handle()),
            debug_ipc::ExceptionType::kUndefinedInstruction);
  EXPECT_EQ(thread->exception_handle()->GetStrategy(), debug_ipc::ExceptionStrategy::kFirstChance);
  EXPECT_TRUE(thread->exception_handle()->GetResolution().is_ok());
  EXPECT_EQ(*thread->exception_handle()->GetResolution(), ExceptionHandle::Resolution::kTryNext);

  // The notification should be sent.
  ASSERT_EQ(harness.stream_backend()->exceptions().size(), 1u);
  EXPECT_EQ(harness.stream_backend()->exceptions()[0].type,
            debug_ipc::ExceptionType::kUndefinedInstruction);
  EXPECT_EQ(harness.stream_backend()->exceptions()[0].exception.strategy,
            debug_ipc::ExceptionStrategy::kFirstChance);

  // Now try to single step over the exception, which will forward the exception and mark it for
  // second chance handling.
  debug_ipc::ResumeRequest step_request;
  step_request.how = debug_ipc::ResumeRequest::How::kStepInstruction;
  thread->ClientResume(step_request);

  // The exception object should be released now, but we should have set the strategy to second
  // chance first.
  EXPECT_EQ(thread->exception_handle(), nullptr);
  EXPECT_EQ(debug_ipc::ExceptionStrategy::kSecondChance, exception_strategy);
  EXPECT_EQ(ExceptionHandle::Resolution::kTryNext, resolution);

  auto second_chance_exception = std::make_unique<MockExceptionHandle>(
      [&resolution](ExceptionHandle::Resolution new_res) { resolution = new_res; },
      [&exception_strategy](debug_ipc::ExceptionStrategy new_strategy) {
        exception_strategy = new_strategy;
      });
  second_chance_exception->set_type(debug_ipc::ExceptionType::kUndefinedInstruction);
  second_chance_exception->SetStrategy(exception_strategy);

  // Now dispatch the second chance exception, simulating a process that doesn't handle its own
  // exceptions.
  thread->OnException(std::move(second_chance_exception));

  // We should have an exception again, but this one should be second chance.
  EXPECT_TRUE(thread->in_exception());
  EXPECT_EQ(thread->exception_handle()->GetType(thread->thread_handle()),
            debug_ipc::ExceptionType::kUndefinedInstruction);
  EXPECT_EQ(thread->exception_handle()->GetStrategy(), debug_ipc::ExceptionStrategy::kSecondChance);
  EXPECT_TRUE(thread->exception_handle()->GetResolution().is_ok());
  EXPECT_EQ(*thread->exception_handle()->GetResolution(), ExceptionHandle::Resolution::kTryNext);

  ASSERT_EQ(harness.stream_backend()->exceptions().size(), 2u);
  EXPECT_EQ(harness.stream_backend()->exceptions()[1].type,
            debug_ipc::ExceptionType::kUndefinedInstruction);
  EXPECT_EQ(harness.stream_backend()->exceptions()[1].exception.strategy,
            debug_ipc::ExceptionStrategy::kSecondChance);

  // Step again.
  thread->ClientResume(step_request);

  // In a real system, this would mean the exception is forwarded up the job tree and would
  // eventually get killed by the root job. For our purposes, we just need to be sure that we
  // released it for the final time.
  EXPECT_FALSE(thread->in_exception());
  // We should not have marked the exception as handled.
  EXPECT_EQ(ExceptionHandle::Resolution::kTryNext, resolution);
}

TEST(DebuggedThread, OnException) {
  MockDebugAgentHarness harness;
  RemoteAPI* remote_api = harness.debug_agent();

  constexpr zx_koid_t kProcessKoid = 0x8723456;
  MockProcess process(harness.debug_agent(), kProcessKoid);

  constexpr zx_koid_t kThreadKoid = 0x8723457;
  MockThread* thread = process.AddThread(kThreadKoid);
  EXPECT_FALSE(thread->in_exception());

  // Policy: general exceptions initially handled as first-chance.
  // Exception: general, first-chance.
  // Expected: no applied strategy.
  {
    debug_ipc::ExceptionStrategy applied_strategy = debug_ipc::ExceptionStrategy::kNone;
    auto exception = std::make_unique<MockExceptionHandle>(
        [](ExceptionHandle::Resolution) {},
        [&applied_strategy](debug_ipc::ExceptionStrategy new_strategy) {
          applied_strategy = new_strategy;
        });
    exception->set_type(debug_ipc::ExceptionType::kGeneral);
    exception->SetStrategy(debug_ipc::ExceptionStrategy::kFirstChance);
    applied_strategy = debug_ipc::ExceptionStrategy::kNone;  // Clear previously set.

    thread->OnException(std::move(exception));

    EXPECT_EQ(debug_ipc::ExceptionStrategy::kNone, applied_strategy);
  }

  // Policy: general exceptions initially handled as first-chance.
  // Exception: general, second-chance.
  // Expected: no applied strategy (as this isn't our initial handling).
  {
    debug_ipc::ExceptionStrategy applied_strategy = debug_ipc::ExceptionStrategy::kNone;
    auto exception = std::make_unique<MockExceptionHandle>(
        [](ExceptionHandle::Resolution) {},
        [&applied_strategy](debug_ipc::ExceptionStrategy new_strategy) {
          applied_strategy = new_strategy;
        });
    exception->set_type(debug_ipc::ExceptionType::kGeneral);
    exception->SetStrategy(debug_ipc::ExceptionStrategy::kSecondChance);
    applied_strategy = debug_ipc::ExceptionStrategy::kNone;  // Clear previously set.

    thread->OnException(std::move(exception));

    EXPECT_EQ(debug_ipc::ExceptionStrategy::kNone, applied_strategy);
  }

  // Update policy so that general exceptions are handled initially as
  // second-chance.
  const debug_ipc::UpdateGlobalSettingsRequest request = {
      .exception_strategies = {
          {
              .type = debug_ipc::ExceptionType::kGeneral,
              .value = debug_ipc::ExceptionStrategy::kSecondChance,
          },
      },
  };
  debug_ipc::UpdateGlobalSettingsReply reply;
  remote_api->OnUpdateGlobalSettings(request, &reply);
  EXPECT_TRUE(reply.status.ok());

  // Policy: general exceptions initially handled as second-chance.
  // Exception: general, first-chance.
  // Expected: applied strategy of second-chance.
  {
    debug_ipc::ExceptionStrategy applied_strategy = debug_ipc::ExceptionStrategy::kNone;
    auto exception = std::make_unique<MockExceptionHandle>(
        [](ExceptionHandle::Resolution) {},
        [&applied_strategy](debug_ipc::ExceptionStrategy new_strategy) {
          applied_strategy = new_strategy;
        });
    exception->set_type(debug_ipc::ExceptionType::kGeneral);
    exception->SetStrategy(debug_ipc::ExceptionStrategy::kFirstChance);
    applied_strategy = debug_ipc::ExceptionStrategy::kNone;  // Clear previously set.

    thread->OnException(std::move(exception));

    EXPECT_EQ(debug_ipc::ExceptionStrategy::kSecondChance, applied_strategy);
    // Since we didn't handle the exception, we expect it to have been closed.
    EXPECT_EQ(nullptr, thread->exception_handle());
  }

  // Policy: general exceptions initially handled as second-chance.
  // Exception: general, second-chance.
  // Expected: no applied strategy.
  {
    debug_ipc::ExceptionStrategy applied_strategy = debug_ipc::ExceptionStrategy::kNone;
    auto exception = std::make_unique<MockExceptionHandle>(
        [](ExceptionHandle::Resolution) {},
        [&applied_strategy](debug_ipc::ExceptionStrategy new_strategy) {
          applied_strategy = new_strategy;
        });
    exception->set_type(debug_ipc::ExceptionType::kGeneral);
    exception->SetStrategy(debug_ipc::ExceptionStrategy::kSecondChance);
    applied_strategy = debug_ipc::ExceptionStrategy::kNone;  // Clear previously set.

    thread->OnException(std::move(exception));

    EXPECT_EQ(debug_ipc::ExceptionStrategy::kNone, applied_strategy);
  }
}

TEST(DebuggedThread, SupportsSecondChanceFalsePreventsDeferral) {
  ThreadTestHarness test;
  ASSERT_NO_FATAL_FAILURE(SetGlobalExceptionStrategy(test.harness.debug_agent(),
                                                     debug_ipc::ExceptionType::kGeneral,
                                                     debug_ipc::ExceptionStrategy::kSecondChance));

  auto [exception, state] = MockExceptionHandle::CreateTracked(debug_ipc::ExceptionType::kGeneral);
  test.thread->OnException(std::move(exception), /*supports_second_chance=*/false);

  EXPECT_TRUE(test.thread->in_exception());
  EXPECT_FALSE(state->strategy_set);
  EXPECT_EQ(test.harness.stream_backend()->exceptions().size(), 1u);

  // Forwarding must not call SetStrategy(kSecondChance) when second-chance is unsupported.
  test.thread->ClientResume(
      debug_ipc::ResumeRequest{.how = debug_ipc::ResumeRequest::How::kForwardAndContinue});
  EXPECT_FALSE(test.thread->in_exception());
  EXPECT_FALSE(state->strategy_set);
  EXPECT_EQ(ExceptionHandle::Resolution::kTryNext, state->resolution);
}

TEST(DebuggedThread, HandleGeneralExceptionNotifiesWhenGetStrategyFails) {
  ThreadTestHarness test;

  auto [exception, state] = MockExceptionHandle::CreateTracked(debug_ipc::ExceptionType::kGeneral);
  exception->set_get_strategy_status(debug::Status("get strategy failed"));

  test.thread->OnException(std::move(exception));

  EXPECT_TRUE(test.thread->in_exception());
  ASSERT_EQ(test.harness.stream_backend()->exceptions().size(), 1u);
  EXPECT_EQ(test.harness.stream_backend()->exceptions()[0].exception.strategy,
            debug_ipc::ExceptionStrategy::kNone);

  test.thread->ClientResume(
      debug_ipc::ResumeRequest{.how = debug_ipc::ResumeRequest::How::kResolveAndContinue});
  EXPECT_FALSE(test.thread->in_exception());
  EXPECT_EQ(ExceptionHandle::Resolution::kHandled, state->resolution);
}

TEST(DebuggedThread, HandleGeneralExceptionNotifiesWhenSetStrategyFails) {
  ThreadTestHarness test;
  ASSERT_NO_FATAL_FAILURE(SetGlobalExceptionStrategy(test.harness.debug_agent(),
                                                     debug_ipc::ExceptionType::kGeneral,
                                                     debug_ipc::ExceptionStrategy::kSecondChance));

  auto [exception, state] = MockExceptionHandle::CreateTracked(
      debug_ipc::ExceptionType::kGeneral, debug_ipc::ExceptionStrategy::kFirstChance);
  exception->set_set_strategy_status(debug::Status("set strategy failed"));

  test.thread->OnException(std::move(exception));

  EXPECT_TRUE(test.thread->in_exception());
  EXPECT_FALSE(state->strategy_set);
  ASSERT_EQ(test.harness.stream_backend()->exceptions().size(), 1u);
  EXPECT_EQ(test.harness.stream_backend()->exceptions()[0].exception.strategy,
            debug_ipc::ExceptionStrategy::kFirstChance);

  test.thread->ClientResume(
      debug_ipc::ResumeRequest{.how = debug_ipc::ResumeRequest::How::kResolveAndContinue});
  EXPECT_FALSE(test.thread->in_exception());
  EXPECT_EQ(ExceptionHandle::Resolution::kHandled, state->resolution);
}

TEST(DebuggedThread, DetachReleasesNonDebugExceptionsAsTryNextAndClearsSingleStep) {
  constexpr std::array<debug_ipc::ExceptionType, 4> kNonDebugTypes = {
      debug_ipc::ExceptionType::kGeneral,
      debug_ipc::ExceptionType::kPageFault,
      debug_ipc::ExceptionType::kPolicyError,
      debug_ipc::ExceptionType::kUndefinedInstruction,
  };

  for (debug_ipc::ExceptionType type : kNonDebugTypes) {
    SCOPED_TRACE(debug_ipc::ExceptionTypeToString(type));

    ThreadTestHarness test;

    test.thread->thread_handle().SetSingleStep(true);
    ASSERT_TRUE(test.thread->mock_thread_handle().single_step());
    ASSERT_FALSE(test.thread->is_client_suspended());

    auto [exception, state] = MockExceptionHandle::CreateTracked(type);
    test.thread->OnException(std::move(exception));
    ASSERT_TRUE(test.thread->in_exception());

    test.process->DetachFromProcess();

    EXPECT_FALSE(test.thread->in_exception());
    EXPECT_TRUE(test.thread->running());
    EXPECT_EQ(ExceptionHandle::Resolution::kTryNext, state->resolution);
    EXPECT_FALSE(state->strategy_set);
    EXPECT_FALSE(test.thread->mock_thread_handle().single_step());
  }
}

TEST(DebuggedThread, DetachClearsClientSuspend) {
  ThreadTestHarness test;

  test.thread->ClientSuspend();
  ASSERT_TRUE(test.thread->is_client_suspended());
  ASSERT_TRUE(test.thread->mock_thread_handle().is_suspended());

  test.process->DetachFromProcess();

  EXPECT_FALSE(test.thread->is_client_suspended());
  EXPECT_FALSE(test.thread->mock_thread_handle().is_suspended());
}

TEST(DebuggedThread, DetachMarksDebuggerSoftwareBreakpointHandled) {
  ThreadTestHarness test;

  constexpr uint64_t kBreakpointAddress = 0x1000;
  test.process->mock_process_handle().mock_memory().AddMemory(kBreakpointAddress, {0, 0, 0, 0});
  ASSERT_TRUE(
      test.harness.AddOrChangeBreakpoint(1, ThreadTestHarness::kProcessKoid, kBreakpointAddress)
          .ok());

  GeneralRegisters regs;
  regs.set_ip(kBreakpointAddress + arch::kExceptionOffsetForSoftwareBreakpoint);
  test.thread->mock_thread_handle().SetGeneralRegisters(regs);

  auto [exception, state] =
      MockExceptionHandle::CreateTracked(debug_ipc::ExceptionType::kSoftwareBreakpoint);
  test.thread->OnException(std::move(exception));
  ASSERT_TRUE(test.thread->in_exception());

  test.process->DetachFromProcess();
  EXPECT_FALSE(test.thread->in_exception());
  EXPECT_EQ(ExceptionHandle::Resolution::kHandled, state->resolution);
}

TEST(DebuggedThread, DetachMarksDebuggerHardwareBreakpointHandled) {
  ThreadTestHarness test;

  constexpr uint64_t kHwBpAddr = 0x6000;
  ASSERT_TRUE(test.harness
                  .AddOrChangeBreakpoint(2, ThreadTestHarness::kProcessKoid, kHwBpAddr,
                                         debug_ipc::BreakpointType::kHardware)
                  .ok());

  GeneralRegisters regs;
  regs.set_ip(kHwBpAddr);
  test.thread->mock_thread_handle().SetGeneralRegisters(regs);

  auto [exception, state] =
      MockExceptionHandle::CreateTracked(debug_ipc::ExceptionType::kHardwareBreakpoint);
  test.thread->OnException(std::move(exception));
  ASSERT_TRUE(test.thread->in_exception());

  test.process->DetachFromProcess();
  EXPECT_FALSE(test.thread->in_exception());
  EXPECT_EQ(ExceptionHandle::Resolution::kHandled, state->resolution);
}

TEST(DebuggedThread, DetachReleasesUnmatchedDebugExceptionsAsTryNext) {
  // Unmatched hardware breakpoint.
  {
    ThreadTestHarness test;

    GeneralRegisters regs;
    regs.set_ip(0x6000);
    test.thread->mock_thread_handle().SetGeneralRegisters(regs);

    auto [exception, state] =
        MockExceptionHandle::CreateTracked(debug_ipc::ExceptionType::kHardwareBreakpoint);
    test.thread->OnException(std::move(exception));
    ASSERT_TRUE(test.thread->in_exception());

    test.thread->OnProcessDetaching();
    EXPECT_FALSE(test.thread->in_exception());
    EXPECT_TRUE(test.thread->running());
    EXPECT_EQ(ExceptionHandle::Resolution::kTryNext, state->resolution);
    EXPECT_FALSE(state->strategy_set);
  }

  // Unmatched watchpoint.
  {
    ThreadTestHarness test;

    constexpr debug::AddressRange kRange(0x7000, 0x7004);
    DebugRegisters debug_regs;
    auto slot = debug_regs.SetWatchpoint(debug_ipc::BreakpointType::kWrite, kRange, 4);
    ASSERT_TRUE(slot.has_value());
    debug_regs.SetForHitWatchpoint(slot->slot);
    test.thread->mock_thread_handle().SetDebugRegisters(debug_regs);

    auto [exception, state] =
        MockExceptionHandle::CreateTracked(debug_ipc::ExceptionType::kWatchpoint);
    test.thread->OnException(std::move(exception));
    ASSERT_TRUE(test.thread->in_exception());

    test.thread->OnProcessDetaching();
    EXPECT_FALSE(test.thread->in_exception());
    EXPECT_TRUE(test.thread->running());
    EXPECT_EQ(ExceptionHandle::Resolution::kTryNext, state->resolution);
    EXPECT_FALSE(state->strategy_set);
  }
}

TEST(DebuggedThread, DetachMarksDebuggerSingleStepHandled) {
  ThreadTestHarness test;

  test.thread->OnException(
      MockExceptionHandle::CreateTracked(debug_ipc::ExceptionType::kGeneral).first);
  ASSERT_TRUE(test.thread->in_exception());

  test.harness.Resume(debug_ipc::ResumeRequest::How::kStepInstruction,
                      ThreadTestHarness::kProcessKoid, ThreadTestHarness::kThreadKoid);
  ASSERT_FALSE(test.thread->in_exception());
  ASSERT_TRUE(test.thread->mock_thread_handle().single_step());

  auto [step_exception, step_state] =
      MockExceptionHandle::CreateTracked(debug_ipc::ExceptionType::kSingleStep);
  test.thread->OnException(std::move(step_exception));
  ASSERT_TRUE(test.thread->in_exception());

  test.process->DetachFromProcess();
  EXPECT_FALSE(test.thread->in_exception());
  EXPECT_EQ(ExceptionHandle::Resolution::kHandled, step_state->resolution);
  EXPECT_FALSE(test.thread->mock_thread_handle().single_step());
}

TEST(DebuggedThread, DetachClearsSingleStepWhenActivelySteppingWithoutException) {
  // Active client single-step.
  {
    ThreadTestHarness test;

    test.thread->OnException(
        MockExceptionHandle::CreateTracked(debug_ipc::ExceptionType::kGeneral).first);
    ASSERT_TRUE(test.thread->in_exception());

    test.harness.Resume(debug_ipc::ResumeRequest::How::kStepInstruction,
                        ThreadTestHarness::kProcessKoid, ThreadTestHarness::kThreadKoid);
    ASSERT_FALSE(test.thread->in_exception());
    ASSERT_TRUE(test.thread->mock_thread_handle().single_step());
    ASSERT_FALSE(test.thread->mock_thread_handle().is_suspended());

    const int wait_calls_before_detach =
        test.thread->mock_thread_handle().wait_for_suspension_calls();
    test.thread->OnProcessDetaching();
    EXPECT_FALSE(test.thread->mock_thread_handle().single_step());
    EXPECT_GT(test.thread->mock_thread_handle().wait_for_suspension_calls_at_last_set_single_step(),
              wait_calls_before_detach);
    EXPECT_TRUE(test.thread->mock_thread_handle().single_step_set_while_suspended());
    EXPECT_FALSE(test.thread->mock_thread_handle().is_suspended());
  }

  // Active breakpoint step-over with an async client suspend.
  {
    ThreadTestHarness test;

    test.thread->set_stepping_over_breakpoint(true);
    test.thread->thread_handle().SetSingleStep(true);
    test.thread->ClientSuspend(/*synchronous=*/false);
    ASSERT_TRUE(test.thread->mock_thread_handle().single_step());
    ASSERT_TRUE(test.thread->is_client_suspended());

    const int wait_calls_before_detach =
        test.thread->mock_thread_handle().wait_for_suspension_calls();
    test.thread->OnProcessDetaching();
    EXPECT_FALSE(test.thread->stepping_over_breakpoint());
    EXPECT_FALSE(test.thread->mock_thread_handle().single_step());
    EXPECT_GT(test.thread->mock_thread_handle().wait_for_suspension_calls_at_last_set_single_step(),
              wait_calls_before_detach);
    EXPECT_TRUE(test.thread->mock_thread_handle().single_step_set_while_suspended());
    EXPECT_FALSE(test.thread->is_client_suspended());
    EXPECT_FALSE(test.thread->mock_thread_handle().is_suspended());
  }
}

TEST(DebuggedThread, DetachReleasesHardcodedSoftwareBreakpointAsTryNext) {
  ThreadTestHarness test;

  constexpr uint64_t kBreakpointAddress = 0x2000;
  auto state = DeliverHardcodedSoftwareBreakpoint(test.process, test.thread, kBreakpointAddress);
  ASSERT_TRUE(test.thread->in_exception());

  test.thread->OnProcessDetaching();
  EXPECT_FALSE(test.thread->in_exception());
  EXPECT_EQ(ExceptionHandle::Resolution::kTryNext, state->resolution);
  EXPECT_FALSE(state->strategy_set);

  auto post_regs = test.thread->mock_thread_handle().GetGeneralRegisters();
  ASSERT_TRUE(post_regs.has_value());
  EXPECT_EQ(kBreakpointAddress + arch::kExceptionOffsetForSoftwareBreakpoint, post_regs->ip());
}

TEST(DebuggedThread, WriteRegistersClearsRewoundSoftwareBreakpointIpBeforeDetach) {
  ThreadTestHarness test;

  constexpr uint64_t kBreakpointAddress = 0x2000;
  auto state = DeliverHardcodedSoftwareBreakpoint(test.process, test.thread, kBreakpointAddress);
  ASSERT_TRUE(test.thread->in_exception());

  constexpr uint64_t kNewIp = 0x3000;
  const debug::RegisterID ip_id =
      GetSpecialRegisterID(arch::GetCurrentArch(), debug::SpecialRegisterType::kIP);
  test.thread->WriteRegisters({debug::RegisterValue(ip_id, kNewIp)});
  GeneralRegisters updated_regs;
  updated_regs.set_ip(kNewIp);
  test.thread->mock_thread_handle().SetGeneralRegisters(updated_regs);

  test.thread->OnProcessDetaching();
  EXPECT_FALSE(test.thread->in_exception());
  EXPECT_EQ(ExceptionHandle::Resolution::kTryNext, state->resolution);

  auto post_regs = test.thread->mock_thread_handle().GetGeneralRegisters();
  ASSERT_TRUE(post_regs.has_value());
  EXPECT_EQ(kNewIp, post_regs->ip());
}

TEST(DebuggedThread, HardcodedSoftwareBreakpointClientResumeMarksHandled) {
  ThreadTestHarness test;

  constexpr uint64_t kBreakpointAddress = 0x2000;
  auto state = DeliverHardcodedSoftwareBreakpoint(test.process, test.thread, kBreakpointAddress);
  ASSERT_TRUE(test.thread->in_exception());

  test.harness.Resume(debug_ipc::ResumeRequest::How::kResolveAndContinue,
                      ThreadTestHarness::kProcessKoid, ThreadTestHarness::kThreadKoid);
  EXPECT_FALSE(test.thread->in_exception());
  EXPECT_EQ(ExceptionHandle::Resolution::kHandled, state->resolution);

  auto post_regs = test.thread->mock_thread_handle().GetGeneralRegisters();
  ASSERT_TRUE(post_regs.has_value());
  EXPECT_EQ(kBreakpointAddress + arch::kBreakInstructionSize, post_regs->ip());
}

TEST(DebuggedThread, DetachMarksRacedSoftwareBreakpointHandledWithoutModifyingIp) {
  ThreadTestHarness test;

  constexpr uint64_t kBreakpointAddress = 0x2000;
  test.process->mock_process_handle().mock_memory().AddMemory(kBreakpointAddress, {0, 0, 0, 0});

  GeneralRegisters regs;
  regs.set_ip(kBreakpointAddress + arch::kExceptionOffsetForSoftwareBreakpoint);
  test.thread->mock_thread_handle().SetGeneralRegisters(regs);

  auto [exception, state] =
      MockExceptionHandle::CreateTracked(debug_ipc::ExceptionType::kSoftwareBreakpoint);
  test.thread->OnException(std::move(exception));
  ASSERT_TRUE(test.thread->in_exception());

  auto pre_detach_regs = test.thread->mock_thread_handle().GetGeneralRegisters();
  ASSERT_TRUE(pre_detach_regs.has_value());
  ASSERT_EQ(kBreakpointAddress, pre_detach_regs->ip());

  test.thread->OnProcessDetaching();
  EXPECT_FALSE(test.thread->in_exception());
  EXPECT_EQ(ExceptionHandle::Resolution::kHandled, state->resolution);
  EXPECT_FALSE(state->strategy_set);

  auto post_regs = test.thread->mock_thread_handle().GetGeneralRegisters();
  ASSERT_TRUE(post_regs.has_value());
  EXPECT_EQ(kBreakpointAddress, post_regs->ip());
}

TEST(DebuggedThread, DetachReleasesLimboSoftwareBreakpointAsTryNextWithoutAdvancingIp) {
  ThreadTestHarness test;

  constexpr uint64_t kExceptionIp = 0x2001;
  GeneralRegisters regs;
  regs.set_ip(kExceptionIp);
  test.thread->mock_thread_handle().SetGeneralRegisters(regs);

  auto [exception, state] =
      MockExceptionHandle::CreateTracked(debug_ipc::ExceptionType::kSoftwareBreakpoint);
  test.thread->set_exception_handle(std::move(exception));
  ASSERT_TRUE(test.thread->in_exception());

  test.thread->OnProcessDetaching();
  EXPECT_FALSE(test.thread->in_exception());
  EXPECT_EQ(ExceptionHandle::Resolution::kTryNext, state->resolution);
  EXPECT_FALSE(state->strategy_set);

  auto post_regs = test.thread->mock_thread_handle().GetGeneralRegisters();
  ASSERT_TRUE(post_regs.has_value());
  EXPECT_EQ(kExceptionIp, post_regs->ip());
}

TEST(DebuggedThread, OnExceptionResetsExceptionWhenRegisterReadFails) {
  ThreadTestHarness test;
  test.thread->mock_thread_handle().set_get_general_registers_fails(true);

  auto [exception, state] = MockExceptionHandle::CreateTracked(debug_ipc::ExceptionType::kGeneral);
  test.thread->OnException(std::move(exception));

  EXPECT_FALSE(test.thread->in_exception());
  EXPECT_EQ(ExceptionHandle::Resolution::kTryNext, state->resolution);
  EXPECT_FALSE(state->strategy_set);
  EXPECT_TRUE(test.harness.stream_backend()->exceptions().empty());
}

}  // namespace

}  // namespace debug_agent
