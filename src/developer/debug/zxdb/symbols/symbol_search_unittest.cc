// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/symbols/symbol_search.h"

#include <memory>
#include <string>
#include <vector>

#include <gtest/gtest.h>

#include "src/developer/debug/zxdb/symbols/index_node.h"
#include "src/developer/debug/zxdb/symbols/loaded_module_symbols.h"
#include "src/developer/debug/zxdb/symbols/mock_module_symbols.h"
#include "src/developer/debug/zxdb/symbols/process_symbols_test_setup.h"
#include "src/lib/fxl/strings/string_printf.h"

namespace zxdb {

namespace {

using Names = std::vector<std::string>;

size_t CountMatches(const ProcessSymbolSearchResult& result) {
  size_t count = 0;
  for (const ModuleSymbolSearchResult& module_result : result.modules) {
    count += module_result.matches.size();
  }
  return count;
}

Names GetNames(const ModuleSymbolSearchResult& module_result) {
  Names names;
  for (const SymbolSearchMatch& match : module_result.matches) {
    names.push_back(match.name);
  }
  return names;
}

TEST(SymbolSearch, SortingFilteringAndUnloadedModules) {
  ProcessSymbolsTestSetup setup;

  // Inject modules out of name and base-address order, plus a module without loaded symbols.
  auto mod_b_high = fxl::MakeRefCounted<MockModuleSymbols>("b_module.so");
  mod_b_high->index().root().AddChild(IndexNode::Kind::kFunction, "HighFunc");
  setup.InjectModule("b_module.so", "build_b_high", 0x3000, mod_b_high);

  auto mod_b_low = fxl::MakeRefCounted<MockModuleSymbols>("b_module.so");
  mod_b_low->index().root().AddChild(IndexNode::Kind::kFunction, "LowFunc");
  setup.InjectModule("b_module.so", "build_b_low", 0x2000, mod_b_low);

  auto mod_a = fxl::MakeRefCounted<MockModuleSymbols>("a_module.so");
  IndexNode* ns = mod_a->index().root().AddChild(IndexNode::Kind::kNamespace, "outer");
  IndexNode* cls = ns->AddChild(IndexNode::Kind::kType, "Widget");
  cls->AddChild(IndexNode::Kind::kFunction, "Draw");
  setup.InjectModule("a_module.so", "build_a", 0x1000, mod_a);

  setup.process().InjectModuleForTesting(
      "c_unloaded.so", "build_c",
      std::make_unique<LoadedModuleSymbols>(nullptr, "build_c", 0x4000, 0));

  // An empty pattern returns every symbol as a "::"-joined name, sorted by (name, base).
  {
    auto result = SearchSymbols(setup.process(), "", std::nullopt);
    ASSERT_TRUE(result.ok()) << result.err().msg();
    EXPECT_FALSE(result.value().truncated);
    EXPECT_EQ(CountMatches(result.value()), 5u);
    ASSERT_EQ(result.value().modules.size(), 3u);

    EXPECT_EQ(result.value().modules[0].module_name, "a_module.so");
    EXPECT_EQ(result.value().modules[0].base_address, 0x1000u);
    EXPECT_EQ(GetNames(result.value().modules[0]),
              (Names{"outer", "outer::Widget", "outer::Widget::Draw"}));

    // The depth and leaf offset of each match describe its position in the scope tree.
    const SymbolSearchMatch& top = result.value().modules[0].matches[0];
    EXPECT_EQ(top.depth, 0u);
    EXPECT_EQ(top.leaf_offset, 0u);
    const SymbolSearchMatch& nested = result.value().modules[0].matches[2];
    EXPECT_EQ(nested.depth, 2u);
    EXPECT_EQ(nested.name.substr(nested.leaf_offset), "Draw");

    EXPECT_EQ(result.value().modules[1].base_address, 0x2000u);
    EXPECT_EQ(GetNames(result.value().modules[1]), (Names{"LowFunc"}));

    EXPECT_EQ(result.value().modules[2].base_address, 0x3000u);
    EXPECT_EQ(GetNames(result.value().modules[2]), (Names{"HighFunc"}));
  }

  // The pattern is case-insensitive and matches the "::"-joined name, so anchors apply to the
  // whole name. Modules with no matches are omitted.
  {
    auto result = SearchSymbols(setup.process(), "^outer::widget::draw$", std::nullopt);
    ASSERT_TRUE(result.ok()) << result.err().msg();
    EXPECT_EQ(CountMatches(result.value()), 1u);
    ASSERT_EQ(result.value().modules.size(), 1u);
    EXPECT_EQ(GetNames(result.value().modules[0]), (Names{"outer::Widget::Draw"}));
  }

  // An anchor on the last component alone doesn't match a nested symbol.
  {
    auto result = SearchSymbols(setup.process(), "^draw", std::nullopt);
    ASSERT_TRUE(result.ok()) << result.err().msg();
    EXPECT_EQ(CountMatches(result.value()), 0u);
    EXPECT_TRUE(result.value().modules.empty());
  }

  // An invalid pattern returns an error.
  {
    auto result = SearchSymbols(setup.process(), "[", std::nullopt);
    ASSERT_TRUE(result.has_error());
    EXPECT_EQ(result.err().msg(), "Could not initialize regex [.");
  }
}

TEST(SymbolSearch, LeafOffsetWithTemplateArguments) {
  ProcessSymbolsTestSetup setup;
  auto mod = fxl::MakeRefCounted<MockModuleSymbols>("a_module.so");
  IndexNode* ns = mod->index().root().AddChild(IndexNode::Kind::kNamespace, "std");
  ns->AddChild(IndexNode::Kind::kType, "vector<std::string>");
  setup.InjectModule("a_module.so", "build_a", 0x1000, mod);

  auto result = SearchSymbols(setup.process(), "vector", std::nullopt);
  ASSERT_TRUE(result.ok()) << result.err().msg();
  ASSERT_EQ(result.value().modules.size(), 1u);
  ASSERT_EQ(result.value().modules[0].matches.size(), 1u);

  // The leaf contains "::" inside its template arguments, so the leaf offset must come from the
  // index structure instead of the last "::" in the name.
  const SymbolSearchMatch& match = result.value().modules[0].matches[0];
  EXPECT_EQ(match.name, "std::vector<std::string>");
  EXPECT_EQ(match.depth, 1u);
  EXPECT_EQ(match.name.substr(match.leaf_offset), "vector<std::string>");
}

TEST(SymbolSearch, MaxResults) {
  constexpr size_t kMaxResults = 3;

  ProcessSymbolsTestSetup setup;
  auto mod_a = fxl::MakeRefCounted<MockModuleSymbols>("a_module.so");
  for (size_t i = 0; i < kMaxResults; i++) {
    mod_a->index().root().AddChild(IndexNode::Kind::kFunction, fxl::StringPrintf("match_%zu", i));
  }
  setup.InjectModule("a_module.so", "build_a", 0x1000, mod_a);

  // Exactly |max_results| matches doesn't report truncation.
  {
    auto result = SearchSymbols(setup.process(), "", kMaxResults);
    ASSERT_TRUE(result.ok()) << result.err().msg();
    EXPECT_FALSE(result.value().truncated);
    EXPECT_EQ(CountMatches(result.value()), kMaxResults);
  }

  auto mod_b = fxl::MakeRefCounted<MockModuleSymbols>("b_module.so");
  mod_b->index().root().AddChild(IndexNode::Kind::kFunction, "other");
  setup.InjectModule("b_module.so", "build_b", 0x2000, mod_b);

  // Symbols after the limit that don't match the pattern don't report truncation.
  {
    auto result = SearchSymbols(setup.process(), "^match_", kMaxResults);
    ASSERT_TRUE(result.ok()) << result.err().msg();
    EXPECT_FALSE(result.value().truncated);
    EXPECT_EQ(CountMatches(result.value()), kMaxResults);
  }

  // One more match after the limit reports truncation and omits the module with the extra match.
  {
    auto result = SearchSymbols(setup.process(), "", kMaxResults);
    ASSERT_TRUE(result.ok()) << result.err().msg();
    EXPECT_TRUE(result.value().truncated);
    EXPECT_EQ(CountMatches(result.value()), kMaxResults);
    ASSERT_EQ(result.value().modules.size(), 1u);
    EXPECT_EQ(result.value().modules[0].module_name, "a_module.so");
  }

  // No limit collects every match.
  {
    auto result = SearchSymbols(setup.process(), "", std::nullopt);
    ASSERT_TRUE(result.ok()) << result.err().msg();
    EXPECT_FALSE(result.value().truncated);
    EXPECT_EQ(CountMatches(result.value()), kMaxResults + 1);
  }
}

}  // namespace

}  // namespace zxdb
