// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/debug_adapter/handlers/request_sym_search.h"

#include <cstdint>
#include <memory>
#include <string>
#include <vector>

#include <gtest/gtest.h>

#include "src/developer/debug/zxdb/client/process.h"
#include "src/developer/debug/zxdb/debug_adapter/context_test.h"
#include "src/developer/debug/zxdb/symbols/index.h"
#include "src/developer/debug/zxdb/symbols/index_node.h"
#include "src/developer/debug/zxdb/symbols/loaded_module_symbols.h"
#include "src/developer/debug/zxdb/symbols/mock_module_symbols.h"
#include "src/developer/debug/zxdb/symbols/process_symbols.h"
#include "src/lib/fxl/strings/string_printf.h"

namespace zxdb {

namespace {

size_t CountMatches(const dap::ZxdbSymSearchResponse& response) {
  size_t count = 0;
  for (const auto& module_result : response.modules) {
    count += module_result.matches.size();
  }
  return count;
}

class RequestSymSearchTest : public DebugAdapterContextTest {
 protected:
  static fxl::RefPtr<MockModuleSymbols> InjectNamedModule(Process* process, const std::string& name,
                                                          const std::string& build_id,
                                                          uint64_t load_address) {
    auto mod_sym = fxl::MakeRefCounted<MockModuleSymbols>(name, build_id, true);
    process->GetSymbols()->InjectModuleForTesting(
        name, build_id, std::make_unique<LoadedModuleSymbols>(mod_sym, build_id, load_address, 0));
    return mod_sym;
  }
};

TEST_F(RequestSymSearchTest, InvalidProcessId) {
  InitializeDebugging();

  {
    dap::ZxdbSymSearchRequest req;
    req.processId = 0;
    auto response = client().send(req);
    context().OnStreamReadable();
    RunClient();

    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Process ID must be positive");
  }

  {
    dap::ZxdbSymSearchRequest req;
    req.processId = -10;
    auto response = client().send(req);
    context().OnStreamReadable();
    RunClient();

    auto got = response.get();
    EXPECT_TRUE(got.error);
    EXPECT_EQ(got.error.message, "Process ID must be positive");
  }
}

TEST_F(RequestSymSearchTest, ProcessNotFound) {
  InitializeDebugging();

  InjectProcess(kProcessKoid);
  RunClient();

  dap::ZxdbSymSearchRequest req;
  req.processId = 9999999;
  auto response = client().send(req);
  context().OnStreamReadable();
  RunClient();

  auto got = response.get();
  EXPECT_TRUE(got.error);
  EXPECT_EQ(got.error.message, "Process not found");
}

TEST_F(RequestSymSearchTest, InvalidRegex) {
  InitializeDebugging();

  InjectProcess(kProcessKoid);
  RunClient();

  dap::ZxdbSymSearchRequest req;
  req.processId = static_cast<dap::integer>(kProcessKoid);
  req.pattern = "[invalid";
  auto response = client().send(req);
  context().OnStreamReadable();
  RunClient();

  auto got = response.get();
  EXPECT_TRUE(got.error);
  EXPECT_EQ(got.error.message, "Could not initialize regex [invalid.");
}

TEST_F(RequestSymSearchTest, DefaultNestedScopingAndModuleSorting) {
  InitializeDebugging();

  Process* process = InjectProcess(kProcessKoid);
  RunClient();

  // Inject modules out of alphabetical order, including a high-bit 64-bit address and an unloaded
  // module, to verify sorting, base address forwarding, and unloaded module omission.
  auto mod_b = InjectNamedModule(process, "b_module.so", "build_b", 0xffffffff80002000ULL);
  IndexNode* ns_b = mod_b->index().root().AddChild(IndexNode::Kind::kNamespace, "pkg");
  ns_b->AddChild(IndexNode::Kind::kFunction, "RunServer");

  auto mod_a = InjectNamedModule(process, "a_module.so", "build_a", 0x1000);
  IndexNode* ns_a = mod_a->index().root().AddChild(IndexNode::Kind::kNamespace, "outer");
  IndexNode* cls_a = ns_a->AddChild(IndexNode::Kind::kType, "Widget");
  cls_a->AddChild(IndexNode::Kind::kFunction, "Draw");
  cls_a->AddChild(IndexNode::Kind::kVar, "kDefaultColor");

  process->GetSymbols()->InjectModuleForTesting(
      "c_unloaded.so", "build_c",
      std::make_unique<LoadedModuleSymbols>(nullptr, "build_c", 0x3000, 0));

  dap::ZxdbSymSearchRequest req;
  req.processId = static_cast<dap::integer>(kProcessKoid);
  auto response = client().send(req);
  context().OnStreamReadable();
  RunClient();

  auto got = response.get();
  ASSERT_FALSE(got.error);
  EXPECT_FALSE(got.response.truncated);
  EXPECT_EQ(CountMatches(got.response), 6u);
  ASSERT_EQ(got.response.modules.size(), 2u);

  EXPECT_EQ(got.response.modules[0].moduleName, "a_module.so");
  EXPECT_EQ(got.response.modules[0].baseAddress, 0x1000);
  std::vector<std::string> expected_a = {
      "outer",
      "outer::Widget",
      "outer::Widget::Draw",
      "outer::Widget::kDefaultColor",
  };
  EXPECT_EQ(got.response.modules[0].matches, expected_a);

  EXPECT_EQ(got.response.modules[1].moduleName, "b_module.so");
  EXPECT_EQ(got.response.modules[1].baseAddress, static_cast<int64_t>(0xffffffff80002000ULL));
  std::vector<std::string> expected_b = {
      "pkg",
      "pkg::RunServer",
  };
  EXPECT_EQ(got.response.modules[1].matches, expected_b);

  // Explicit empty pattern behaves identically to omitting pattern.
  req.pattern = "";
  auto empty_pattern_response = client().send(req);
  context().OnStreamReadable();
  RunClient();
  auto got_empty_pattern = empty_pattern_response.get();
  ASSERT_FALSE(got_empty_pattern.error);
  EXPECT_EQ(CountMatches(got_empty_pattern.response), 6u);
  EXPECT_EQ(got_empty_pattern.response.modules.size(), 2u);
}

TEST_F(RequestSymSearchTest, CaseInsensitivePatternAndEmptyModuleOmission) {
  InitializeDebugging();

  Process* process = InjectProcess(kProcessKoid);
  RunClient();

  auto mod_a = InjectNamedModule(process, "a_module.so", "build_a", 0x1000);
  IndexNode* ns_a = mod_a->index().root().AddChild(IndexNode::Kind::kNamespace, "outer");
  ns_a->AddChild(IndexNode::Kind::kFunction, "AlphaHelper");

  auto mod_b = InjectNamedModule(process, "b_module.so", "build_b", 0x2000);
  IndexNode* ns_b = mod_b->index().root().AddChild(IndexNode::Kind::kNamespace, "pkg");
  ns_b->AddChild(IndexNode::Kind::kFunction, "TargetSymbol");
  ns_b->AddChild(IndexNode::Kind::kFunction, "OtherSymbol");

  dap::ZxdbSymSearchRequest req;
  req.processId = static_cast<dap::integer>(kProcessKoid);
  req.pattern = "targetsymbol";
  auto response = client().send(req);
  context().OnStreamReadable();
  RunClient();

  auto got = response.get();
  ASSERT_FALSE(got.error);
  EXPECT_FALSE(got.response.truncated);
  EXPECT_EQ(CountMatches(got.response), 1u);
  ASSERT_EQ(got.response.modules.size(), 1u);
  EXPECT_EQ(got.response.modules[0].moduleName, "b_module.so");
  EXPECT_EQ(got.response.modules[0].baseAddress, 0x2000);
  ASSERT_EQ(got.response.modules[0].matches.size(), 1u);
  EXPECT_EQ(got.response.modules[0].matches[0], "pkg::TargetSymbol");
}

TEST_F(RequestSymSearchTest, TruncationAndListAll) {
  InitializeDebugging();

  Process* process = InjectProcess(kProcessKoid);
  RunClient();

  constexpr size_t kExtraSymbols = 50;
  constexpr size_t kTotalSymbols = kSymSearchDefaultLimit + kExtraSymbols;
  auto mod = InjectNamedModule(process, "large_module.so", "build_large", 0x4000);
  for (size_t i = 0; i < kTotalSymbols; i++) {
    mod->index().root().AddChild(IndexNode::Kind::kFunction, fxl::StringPrintf("sym_%03zu", i));
  }

  // Default request truncates at kSymSearchDefaultLimit matches.
  {
    dap::ZxdbSymSearchRequest req;
    req.processId = static_cast<dap::integer>(kProcessKoid);
    auto response = client().send(req);
    context().OnStreamReadable();
    RunClient();

    auto got = response.get();
    ASSERT_FALSE(got.error);
    EXPECT_TRUE(got.response.truncated);
    EXPECT_EQ(CountMatches(got.response), kSymSearchDefaultLimit);
    ASSERT_EQ(got.response.modules.size(), 1u);
    EXPECT_EQ(got.response.modules[0].matches.size(), kSymSearchDefaultLimit);
  }

  // Request with `all = true` returns all matches without truncation.
  {
    dap::ZxdbSymSearchRequest req;
    req.processId = static_cast<dap::integer>(kProcessKoid);
    req.all = true;
    auto response = client().send(req);
    context().OnStreamReadable();
    RunClient();

    auto got = response.get();
    ASSERT_FALSE(got.error);
    EXPECT_FALSE(got.response.truncated);
    EXPECT_EQ(CountMatches(got.response), kTotalSymbols);
    ASSERT_EQ(got.response.modules.size(), 1u);
    EXPECT_EQ(got.response.modules[0].matches.size(), kTotalSymbols);
  }
}

}  // namespace

}  // namespace zxdb
