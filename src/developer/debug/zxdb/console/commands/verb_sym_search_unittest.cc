// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <string>

#include <gtest/gtest.h>

#include "src/developer/debug/shared/string_util.h"
#include "src/developer/debug/zxdb/console/console_test.h"
#include "src/developer/debug/zxdb/symbols/index_node.h"
#include "src/developer/debug/zxdb/symbols/mock_module_symbols.h"
#include "src/lib/fxl/strings/string_printf.h"

namespace zxdb {

namespace {

// Matches the default result limit of the console sym-search verb.
constexpr size_t kSymSearchListLimit = 200;

class VerbSymSearch : public ConsoleTest {
 protected:
  std::string RunCommandAndCollectOutput(const std::string& line) {
    console().FlushOutputEvents();
    console().ProcessInputLine(line);
    std::string combined;
    while (console().HasOutputEvent()) {
      auto event = console().GetOutputEvent();
      EXPECT_EQ(MockConsole::OutputEvent::Type::kOutput, event.type);
      combined += event.output.AsString();
      combined += '\n';
    }
    return combined;
  }
};

TEST_F(VerbSymSearch, SymSearchFilteringAndUnfold) {
  auto mod = InjectMockModule(process(), 0x10000, "build_id_search", true);
  IndexNode* ns = mod->index().root().AddChild(IndexNode::Kind::kNamespace, "outer");
  IndexNode* cls = ns->AddChild(IndexNode::Kind::kType, "Widget");
  cls->AddChild(IndexNode::Kind::kFunction, "Draw");

  std::string text = RunCommandAndCollectOutput("sym-search");
  EXPECT_TRUE(debug::StringContains(text, "mock_module"));
  EXPECT_TRUE(debug::StringContains(text, "outer::Widget::Draw"));
  EXPECT_TRUE(debug::StringContains(text, "Displaying 3 entries."));

  text = RunCommandAndCollectOutput("sym-search draw");
  EXPECT_TRUE(debug::StringContains(text, "outer::Widget::Draw"));
  EXPECT_TRUE(debug::StringContains(text, "Displaying 1 entries."));

  text = RunCommandAndCollectOutput("sym-search --unfold");
  EXPECT_TRUE(debug::StringContains(text, "  Widget"));
  EXPECT_TRUE(debug::StringContains(text, "    Draw"));
  EXPECT_TRUE(debug::StringContains(text, "Displaying 3 entries."));

  // With --unfold, the regex still matches the full "::"-joined name.
  text = RunCommandAndCollectOutput("sym-search --unfold ^outer::widget::draw$");
  EXPECT_TRUE(debug::StringContains(text, "    Draw"));
  EXPECT_TRUE(debug::StringContains(text, "Displaying 1 entries."));
}

TEST_F(VerbSymSearch, SymSearchTruncationAndAll) {
  auto mod = InjectMockModule(process(), 0x20000, "build_id_large", true);
  constexpr size_t kExtraSymbols = 10;
  for (size_t i = 0; i < kSymSearchListLimit + kExtraSymbols; i++) {
    mod->index().root().AddChild(IndexNode::Kind::kFunction, fxl::StringPrintf("sym_%03zu", i));
  }

  std::string text = RunCommandAndCollectOutput("sym-search");
  EXPECT_TRUE(debug::StringContains(
      text, fxl::StringPrintf("Limiting results to %zu. Make a more specific filter or use --all.",
                              kSymSearchListLimit)));

  text = RunCommandAndCollectOutput("sym-search --all");
  EXPECT_TRUE(debug::StringContains(
      text, fxl::StringPrintf("Displaying %zu entries.", kSymSearchListLimit + kExtraSymbols)));
}

TEST_F(VerbSymSearch, SymSearchErrors) {
  std::string text = RunCommandAndCollectOutput("sym-search a b");
  EXPECT_TRUE(debug::StringContains(text, "Too many arguments"));

  text = RunCommandAndCollectOutput("sym-search [");
  EXPECT_TRUE(debug::StringContains(text, "Could not initialize regex"));
}

}  // namespace

}  // namespace zxdb
