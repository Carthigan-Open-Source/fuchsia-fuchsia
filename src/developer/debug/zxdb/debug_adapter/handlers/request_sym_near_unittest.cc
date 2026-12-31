// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/debug_adapter/handlers/request_sym_near.h"

#include <cstdint>

#include <gtest/gtest.h>

#include "src/developer/debug/zxdb/client/mock_frame.h"
#include "src/developer/debug/zxdb/client/process.h"
#include "src/developer/debug/zxdb/client/thread.h"
#include "src/developer/debug/zxdb/common/address_range.h"
#include "src/developer/debug/zxdb/common/address_ranges.h"
#include "src/developer/debug/zxdb/debug_adapter/context_test.h"
#include "src/developer/debug/zxdb/symbols/elf_symbol.h"
#include "src/developer/debug/zxdb/symbols/elf_symbol_record.h"
#include "src/developer/debug/zxdb/symbols/file_line.h"
#include "src/developer/debug/zxdb/symbols/function.h"
#include "src/developer/debug/zxdb/symbols/location.h"
#include "src/developer/debug/zxdb/symbols/mock_module_symbols.h"
#include "src/developer/debug/zxdb/symbols/mock_symbol_data_provider.h"
#include "src/developer/debug/zxdb/symbols/symbol_context.h"

namespace zxdb {

namespace {

using RequestSymNearTest = DebugAdapterContextTest;

TEST_F(RequestSymNearTest, ResolveFunctionWithFileLineAndOffset) {
  InitializeDebugging();

  constexpr uint64_t kLoadAddress = 0x100000;
  constexpr uint64_t kFuncStart = 0x101000;
  constexpr uint64_t kQueryAddr = 0x101024;

  Process* process = InjectProcess(kProcessKoid);
  fxl::RefPtr<MockModuleSymbols> mod = InjectMockModule(process, kLoadAddress);

  SymbolContext sym_context(kLoadAddress);
  auto func = fxl::MakeRefCounted<Function>(DwarfTag::kSubprogram);
  func->set_assigned_name("MyFunction");
  func->set_code_ranges(AddressRanges(AddressRange(kFuncStart - kLoadAddress, 0x1100)));

  Location loc(kQueryAddr, FileLine("src/my_file.cc", 42), 8, sym_context, func);
  mod->AddSymbolLocations(kQueryAddr, {loc});

  dap::ZxdbSymNearRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  req.expression = "0x101024";
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  ASSERT_FALSE(got.error) << got.error.message;
  EXPECT_EQ(got.response.address, static_cast<int64_t>(kQueryAddr));
  ASSERT_TRUE(got.response.symbolName.has_value());
  EXPECT_EQ(*got.response.symbolName, "MyFunction");
  ASSERT_TRUE(got.response.symbolOffset.has_value());
  EXPECT_EQ(*got.response.symbolOffset, "0x24");
  ASSERT_TRUE(got.response.file.has_value());
  EXPECT_EQ(*got.response.file, "src/my_file.cc");
  ASSERT_TRUE(got.response.line.has_value());
  EXPECT_EQ(*got.response.line, 42);
  ASSERT_TRUE(got.response.column.has_value());
  EXPECT_EQ(*got.response.column, 8);
}

TEST_F(RequestSymNearTest, ResolveElfSymbolOffset) {
  InitializeDebugging();

  constexpr uint64_t kLoadAddress = 0x200000;
  constexpr uint64_t kRelativeSymAddr = 0x2000;
  constexpr uint64_t kQueryAddr = kLoadAddress + kRelativeSymAddr + 0x10;

  Process* process = InjectProcess(kProcessKoid);
  fxl::RefPtr<MockModuleSymbols> mod = InjectMockModule(process, kLoadAddress);

  SymbolContext sym_context(kLoadAddress);
  ElfSymbolRecord record(ElfSymbolType::kNormal, kRelativeSymAddr, 0x100, "_Z9ElfHelperv");
  record.unmangled_name = "ElfHelper()";
  auto elf_sym = fxl::MakeRefCounted<ElfSymbol>(mod->GetWeakPtr(), record);

  // Invalid FileLine with a nonzero column should not emit an orphaned column field.
  Location loc(kQueryAddr, FileLine(), 12, sym_context, elf_sym);
  mod->AddSymbolLocations(kQueryAddr, {loc});

  dap::ZxdbSymNearRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  req.expression = "0x200000 + 0x2010";
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  ASSERT_FALSE(got.error) << got.error.message;
  EXPECT_EQ(got.response.address, static_cast<int64_t>(kQueryAddr));
  ASSERT_TRUE(got.response.symbolName.has_value());
  EXPECT_EQ(*got.response.symbolName, "ElfHelper()");
  ASSERT_TRUE(got.response.symbolOffset.has_value());
  EXPECT_EQ(*got.response.symbolOffset, "0x10");
  EXPECT_FALSE(got.response.file.has_value());
  EXPECT_FALSE(got.response.line.has_value());
  EXPECT_FALSE(got.response.column.has_value());
}

TEST_F(RequestSymNearTest, ResolveHigh64BitAddressViaExpression) {
  InitializeDebugging();

  constexpr uint64_t kLoadAddress = 0xffff800000100000ULL;
  constexpr uint64_t kFuncOffset = 0x1000;
  constexpr uint64_t kQueryAddr = kLoadAddress + kFuncOffset + 0x24;

  Process* process = InjectProcess(kProcessKoid);
  fxl::RefPtr<MockModuleSymbols> mod = InjectMockModule(process, kLoadAddress);

  SymbolContext sym_context(kLoadAddress);
  auto func = fxl::MakeRefCounted<Function>(DwarfTag::kSubprogram);
  func->set_assigned_name("KernelFunc");
  func->set_code_ranges(AddressRanges(AddressRange(kFuncOffset, kFuncOffset + 0x100)));

  Location loc(kQueryAddr, FileLine("kernel/entry.cc", 12), 0, sym_context, func);
  mod->AddSymbolLocations(kQueryAddr, {loc});

  dap::ZxdbSymNearRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  req.expression = "0xffff800000101024";
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  ASSERT_FALSE(got.error) << got.error.message;
  EXPECT_EQ(got.response.address, static_cast<int64_t>(kQueryAddr));
  ASSERT_TRUE(got.response.symbolName.has_value());
  EXPECT_EQ(*got.response.symbolName, "KernelFunc");
  ASSERT_TRUE(got.response.symbolOffset.has_value());
  EXPECT_EQ(*got.response.symbolOffset, "0x24");
}

TEST_F(RequestSymNearTest, ResolveUnsymbolizedAndZeroAddress) {
  InitializeDebugging();

  InjectProcess(kProcessKoid);

  // Non-zero unsymbolized address.
  {
    dap::ZxdbSymNearRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.expression = "0xdeadbeef";
    auto response = client().send(req);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();

    auto got = response.get();
    ASSERT_FALSE(got.error) << got.error.message;
    EXPECT_EQ(got.response.address, 0xdeadbeef);
    EXPECT_FALSE(got.response.symbolName.has_value());
    EXPECT_FALSE(got.response.symbolOffset.has_value());
    EXPECT_FALSE(got.response.file.has_value());
    EXPECT_FALSE(got.response.line.has_value());
    EXPECT_FALSE(got.response.column.has_value());
  }

  // Zero address.
  {
    dap::ZxdbSymNearRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.expression = "0";
    auto response = client().send(req);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();

    auto got = response.get();
    ASSERT_FALSE(got.error) << got.error.message;
    EXPECT_EQ(got.response.address, 0);
    EXPECT_FALSE(got.response.symbolName.has_value());
    EXPECT_FALSE(got.response.symbolOffset.has_value());
    EXPECT_FALSE(got.response.file.has_value());
    EXPECT_FALSE(got.response.line.has_value());
    EXPECT_FALSE(got.response.column.has_value());
  }
}

TEST_F(RequestSymNearTest, ResolveInModuleUnsymbolizedAddress) {
  InitializeDebugging();

  constexpr uint64_t kLoadAddress = 0x100000;
  constexpr uint64_t kQueryAddr = kLoadAddress + 0x10;

  Process* process = InjectProcess(kProcessKoid);
  InjectMockModule(process, kLoadAddress);

  dap::ZxdbSymNearRequest req;
  req.processId = static_cast<int64_t>(kProcessKoid);
  req.expression = "0x100010";
  auto response = client().send(req);

  context().OnStreamReadable();
  loop().RunUntilNoTasks();
  RunPendingClientCalls();

  auto got = response.get();
  ASSERT_FALSE(got.error) << got.error.message;
  EXPECT_EQ(got.response.address, static_cast<int64_t>(kQueryAddr));
  EXPECT_FALSE(got.response.symbolName.has_value());
  EXPECT_FALSE(got.response.symbolOffset.has_value());
  EXPECT_FALSE(got.response.file.has_value());
  EXPECT_FALSE(got.response.line.has_value());
  EXPECT_FALSE(got.response.column.has_value());
}

TEST_F(RequestSymNearTest, EvaluateFrameRegisterExpression) {
  InitializeDebugging();

  constexpr uint64_t kLoadAddress = 0x400000;
  constexpr uint64_t kPcAddress = 0x401234;

  Process* process = InjectProcess(kProcessKoid);
  fxl::RefPtr<MockModuleSymbols> mod = InjectMockModule(process, kLoadAddress);
  Thread* thread = InjectThread(kProcessKoid, kThreadKoid);

  SymbolContext sym_context(kLoadAddress);
  auto func = fxl::MakeRefCounted<Function>(DwarfTag::kSubprogram);
  func->set_assigned_name("StoppedFunc");
  func->set_code_ranges(AddressRanges(AddressRange(0x1200, 0x1300)));

  Location loc(kPcAddress, FileLine("src/stopped.cc", 99), 0, sym_context, func);
  mod->AddSymbolLocations(kPcAddress, {loc});

  auto mock_frame = std::make_unique<MockFrame>(&session(), thread, loc, 0x7fff0000);
  mock_frame->GetMockSymbolDataProvider()->set_arch(debug::Arch::kX64);
  mock_frame->GetMockSymbolDataProvider()->AddRegisterValue(debug::RegisterID::kX64_rax, true,
                                                            kPcAddress);
  std::vector<std::unique_ptr<Frame>> frames;
  frames.push_back(std::move(mock_frame));
  InjectExceptionWithStack(kProcessKoid, kThreadKoid, debug_ipc::ExceptionType::kSingleStep,
                           std::move(frames), true);
  RunPendingClientCalls();

  dap::integer frame_id = context().IdForFrame(kThreadKoid, 0);

  // Frame scope evaluates registers; the process comes from the frame.
  {
    dap::ZxdbSymNearRequest req;
    req.frameId = frame_id;
    req.expression = "$reg(rax)";
    auto response = client().send(req);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();

    auto got = response.get();
    ASSERT_FALSE(got.error) << got.error.message;
    EXPECT_EQ(got.response.address, static_cast<int64_t>(kPcAddress));
    ASSERT_TRUE(got.response.symbolName.has_value());
    EXPECT_EQ(*got.response.symbolName, "StoppedFunc");
    ASSERT_TRUE(got.response.symbolOffset.has_value());
    EXPECT_EQ(*got.response.symbolOffset, "0x34");
    ASSERT_TRUE(got.response.file.has_value());
    EXPECT_EQ(*got.response.file, "src/stopped.cc");
    ASSERT_TRUE(got.response.line.has_value());
    EXPECT_EQ(*got.response.line, 99);
  }

  // Numeric literals also work in frame scope.
  {
    dap::ZxdbSymNearRequest req;
    req.frameId = frame_id;
    req.expression = "0x401234";
    auto response = client().send(req);

    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();

    auto got = response.get();
    ASSERT_FALSE(got.error) << got.error.message;
    EXPECT_EQ(got.response.address, static_cast<int64_t>(kPcAddress));
    ASSERT_TRUE(got.response.symbolName.has_value());
    EXPECT_EQ(*got.response.symbolName, "StoppedFunc");
  }

  // processId and frameId are mutually exclusive.
  {
    dap::ZxdbSymNearRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.frameId = frame_id;
    req.expression = "$reg(rax)";
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Specify exactly one of processId or frameId");
  }
}

TEST_F(RequestSymNearTest, InvalidArgumentsAndErrors) {
  InitializeDebugging();

  InjectProcess(kProcessKoid);

  // Empty address expression.
  {
    dap::ZxdbSymNearRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.expression = "";
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Address expression is required");
  }

  // Whitespace-only address expression.
  {
    dap::ZxdbSymNearRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.expression = "   \t";
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Address expression is required");
  }

  // C-style octal literals are rejected the same way as in the console.
  {
    dap::ZxdbSymNearRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.expression = "0400";
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
  }

  // Neither processId nor frameId.
  {
    dap::ZxdbSymNearRequest req;
    req.expression = "0x1000";
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Specify exactly one of processId or frameId");
  }

  // Non-positive processId.
  {
    dap::ZxdbSymNearRequest req;
    req.processId = 0;
    req.expression = "0x1000";
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Process not found");
  }

  // Unknown processId.
  {
    dap::ZxdbSymNearRequest req;
    req.processId = 999999;
    req.expression = "0x1000";
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Process not found");
  }

  // Non-positive frameId.
  {
    dap::ZxdbSymNearRequest req;
    req.frameId = 0;
    req.expression = "0x1000";
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Invalid frame ID");
  }

  // Invalid frameId.
  {
    dap::ZxdbSymNearRequest req;
    req.frameId = 9999;
    req.expression = "0x1000";
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Invalid frame ID");
  }

  // Invalid expression syntax.
  {
    dap::ZxdbSymNearRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.expression = "0x1000 +";
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
  }

  // Empty-block expression producing an untyped value.
  {
    dap::ZxdbSymNearRequest req;
    req.processId = static_cast<int64_t>(kProcessKoid);
    req.expression = "{}";
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Expression did not produce a value.");
  }

  // Running thread with frameId should be rejected.
  {
    Thread* thread = InjectThread(kProcessKoid, kThreadKoid);
    std::vector<std::unique_ptr<Frame>> frames;
    frames.push_back(std::make_unique<MockFrame>(&session(), thread, Location(), 0x2000));
    thread->GetStack().SetFramesForTest(std::move(frames), true);
    dap::integer frame_id = context().IdForFrame(kThreadKoid, 0);
    RunPendingClientCalls();

    dap::ZxdbSymNearRequest req;
    req.frameId = frame_id;
    req.expression = "$reg(rax)";
    auto response = client().send(req);
    context().OnStreamReadable();
    loop().RunUntilNoTasks();
    RunPendingClientCalls();
    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_NE(got.error.message.find("Thread should be suspended"), std::string::npos);
  }
}

}  // namespace

}  // namespace zxdb
