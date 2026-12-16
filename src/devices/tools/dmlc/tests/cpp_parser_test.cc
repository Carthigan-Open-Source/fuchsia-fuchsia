// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.driver.metadata/cpp/fidl.h>

#include <string>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "cpp_parser_test_generated.h"

namespace {

using cpp_parser_test_generated::EmptyMarker;
using cpp_parser_test_generated::Mode;
using cpp_parser_test_generated::ResetConfig;
using cpp_parser_test_generated::StrictConfig;
using fuchsia_driver_metadata::Dictionary;
using fuchsia_driver_metadata::DictionaryEntry;
using fuchsia_driver_metadata::DictionaryValue;

DictionaryEntry Entry(std::string key, DictionaryValue value) {
  return DictionaryEntry(std::move(key), std::move(value));
}

Dictionary MakeDict(std::vector<DictionaryEntry> entries) {
  Dictionary dict;
  dict.entries(std::move(entries));
  return dict;
}

std::vector<DictionaryEntry> MinimalEntries() {
  std::vector<DictionaryEntry> entries;
  entries.push_back(Entry("enabled", DictionaryValue::WithBoolean(true)));
  entries.push_back(Entry("name", DictionaryValue::WithStr("dev")));
  entries.push_back(Entry("mode", DictionaryValue::WithStr("Low")));
  entries.push_back(Entry("modes", DictionaryValue::WithStrVec({"Off"})));
  entries.push_back(Entry("req_box.id", DictionaryValue::WithInt64(7)));
  entries.push_back(Entry("req_empty", DictionaryValue::WithBoolean(true)));
  entries.push_back(Entry("items._count", DictionaryValue::WithInt64(0)));
  return entries;
}

TEST(CppParserRuntimeTest, EmptyStructRequiresTrueBooleanMarker) {
  EXPECT_FALSE(EmptyMarker::Parse(MakeDict({}), "marker").has_value());

  EXPECT_TRUE(
      EmptyMarker::Parse(MakeDict({Entry("marker", DictionaryValue::WithBoolean(true))}), "marker")
          .has_value());

  EXPECT_FALSE(
      EmptyMarker::Parse(MakeDict({Entry("marker", DictionaryValue::WithBoolean(false))}), "marker")
          .has_value());

  EXPECT_FALSE(
      EmptyMarker::Parse(MakeDict({Entry("marker", DictionaryValue::WithInt64(1))}), "marker")
          .has_value());

  EXPECT_FALSE(
      EmptyMarker::Parse(MakeDict({Entry("marker", DictionaryValue::WithStr("true"))}), "marker")
          .has_value());

  EXPECT_FALSE(EmptyMarker::Parse(
                   MakeDict({Entry("marker.child", DictionaryValue::WithBoolean(true))}), "marker")
                   .has_value());
}

TEST(CppParserRuntimeTest, OptionalAndRequiredEmptyStructsInRootConfig) {
  // Optional empty struct must be std::nullopt when absent.
  auto parsed = StrictConfig::Parse(MakeDict(MinimalEntries()));
  ASSERT_TRUE(parsed.has_value());
  EXPECT_FALSE(parsed->opt_empty.has_value());
  EXPECT_FALSE(parsed->reset.has_value());

  // Optional empty struct parses when its boolean(true) marker is present.
  auto with_opt = MinimalEntries();
  with_opt.push_back(Entry("opt_empty", DictionaryValue::WithBoolean(true)));
  auto parsed_with_opt = StrictConfig::Parse(MakeDict(std::move(with_opt)));
  ASSERT_TRUE(parsed_with_opt.has_value());
  EXPECT_TRUE(parsed_with_opt->opt_empty.has_value());

  // Missing required empty struct fails parsing.
  auto missing_req = MinimalEntries();
  std::erase_if(missing_req, [](const DictionaryEntry& e) { return e.key() == "req_empty"; });
  EXPECT_FALSE(StrictConfig::Parse(MakeDict(std::move(missing_req))).has_value());

  // Required empty struct with boolean(false) fails parsing.
  auto false_req = MinimalEntries();
  for (auto& e : false_req) {
    if (e.key() == "req_empty") {
      e.value(DictionaryValue::WithBoolean(false));
    }
  }
  EXPECT_FALSE(StrictConfig::Parse(MakeDict(std::move(false_req))).has_value());
}

TEST(CppParserRuntimeTest, VectorOfEmptyStructs) {
  auto entries = MinimalEntries();
  entries.push_back(Entry("empty_items._count", DictionaryValue::WithInt64(2)));
  entries.push_back(Entry("empty_items.0", DictionaryValue::WithBoolean(true)));
  entries.push_back(Entry("empty_items.1", DictionaryValue::WithBoolean(true)));

  auto parsed = StrictConfig::Parse(MakeDict(std::move(entries)));
  ASSERT_TRUE(parsed.has_value());
  ASSERT_TRUE(parsed->empty_items.has_value());
  EXPECT_EQ(parsed->empty_items->size(), 2u);

  // Missing element marker causes the optional vector to fail to parse.
  auto missing_elem = MinimalEntries();
  missing_elem.push_back(Entry("empty_items._count", DictionaryValue::WithInt64(2)));
  missing_elem.push_back(Entry("empty_items.0", DictionaryValue::WithBoolean(true)));

  auto parsed_missing = StrictConfig::Parse(MakeDict(std::move(missing_elem)));
  ASSERT_TRUE(parsed_missing.has_value());
  EXPECT_FALSE(parsed_missing->empty_items.has_value());
}

TEST(CppParserRuntimeTest, AllOptionalStructEmptyObjectMarkerAndFields) {
  // Absent all-optional struct returns std::nullopt.
  EXPECT_FALSE(ResetConfig::Parse(MakeDict({}), "reset").has_value());

  // Present with boolean(false) and no fields returns std::nullopt.
  EXPECT_FALSE(
      ResetConfig::Parse(MakeDict({Entry("reset", DictionaryValue::WithBoolean(false))}), "reset")
          .has_value());

  // Empty object `{}` serialized as boolean(true) parses as present with empty fields.
  auto empty_obj =
      ResetConfig::Parse(MakeDict({Entry("reset", DictionaryValue::WithBoolean(true))}), "reset");
  ASSERT_TRUE(empty_obj.has_value());
  EXPECT_FALSE(empty_obj->timeout_ms.has_value());
  EXPECT_FALSE(empty_obj->ignored_error_codes.has_value());

  // Populated fields parse normally without a marker entry.
  auto populated = ResetConfig::Parse(
      MakeDict({Entry("reset.timeout_ms", DictionaryValue::WithInt64(500))}), "reset");
  ASSERT_TRUE(populated.has_value());
  ASSERT_TRUE(populated->timeout_ms.has_value());
  EXPECT_EQ(*populated->timeout_ms, 500u);
  EXPECT_FALSE(populated->ignored_error_codes.has_value());

  // Nested inside an item vector, both populated and empty-object markers work side by side.
  auto entries = MinimalEntries();
  std::erase_if(entries, [](const DictionaryEntry& e) { return e.key() == "items._count"; });
  entries.push_back(Entry("items._count", DictionaryValue::WithInt64(2)));
  entries.push_back(Entry("items.0.id", DictionaryValue::WithInt64(100)));
  entries.push_back(Entry("items.0.mode", DictionaryValue::WithStr("High")));
  entries.push_back(Entry("items.0.reset.timeout_ms", DictionaryValue::WithInt64(25)));
  entries.push_back(Entry("items.1.id", DictionaryValue::WithInt64(101)));
  entries.push_back(Entry("items.1.reset", DictionaryValue::WithBoolean(true)));

  auto parsed = StrictConfig::Parse(MakeDict(std::move(entries)));
  ASSERT_TRUE(parsed.has_value());
  ASSERT_EQ(parsed->items.size(), 2u);
  EXPECT_EQ(parsed->items[0].id, 100u);
  EXPECT_EQ(parsed->items[0].mode, Mode::kHigh);
  ASSERT_TRUE(parsed->items[0].reset.has_value());
  EXPECT_EQ(parsed->items[0].reset->timeout_ms, 25u);
  EXPECT_EQ(parsed->items[1].id, 101u);
  EXPECT_FALSE(parsed->items[1].mode.has_value());
  ASSERT_TRUE(parsed->items[1].reset.has_value());
  EXPECT_FALSE(parsed->items[1].reset->timeout_ms.has_value());
}

}  // namespace
