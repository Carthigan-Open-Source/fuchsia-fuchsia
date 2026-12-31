// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/inspect/cpp/hierarchy.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/inspect/cpp/reader.h>

#include <cstdint>
#include <cstring>
#include <fstream>
#include <limits>
#include <sstream>
#include <string>
#include <string_view>
#include <unordered_map>
#include <utility>

#include <gtest/gtest.h>
#include <hwreg/bitfields.h>
#include <hwreg/i2c.h>
#include <hwreg/inspect.h>
#include <hwreg/mmio.h>
#include <rapidjson/document.h>
#include <rapidjson/error/en.h>

namespace {

// Golden example registers shared with testdata/golden.json.
class StatusReg : public hwreg::RegisterBase<StatusReg, uint32_t, hwreg::EnablePrinter> {
 public:
  // Bits 31..28 are intentionally undefined so they appear in "raw" without a field property.
  DEF_FIELD(23, 16, count);
  DEF_RSVDZ_FIELD(11, 8);
  DEF_FIELD(7, 4, mode);
  DEF_BIT(1, error);
  DEF_BIT(0, enabled);

  static auto Get() { return hwreg::RegisterAddr<StatusReg>(0x00); }
};

class WideReg : public hwreg::RegisterBase<WideReg, uint64_t, hwreg::EnablePrinter> {
 public:
  DEF_BIT(63, high_flag);
  // Bits 62..48 are intentionally undefined.
  DEF_FIELD(47, 16, span_value);
  DEF_FIELD(15, 0, low_id);

  static auto Get() { return hwreg::RegisterAddr<WideReg>(0x08); }
};

class ChannelReg : public hwreg::RegisterBase<ChannelReg, uint32_t, hwreg::EnablePrinter> {
 public:
  DEF_FIELD(7, 4, level);
  DEF_BIT(0, active);

  static auto Get(uint32_t index) { return hwreg::RegisterAddr<ChannelReg>(0x10 + (index * 4)); }
};

class MixedReg : public hwreg::RegisterBase<MixedReg, uint32_t, hwreg::EnablePrinter> {
 public:
  DEF_UNSHIFTED_FIELD(31, 24, unshifted);
  DEF_FIELD(15, 8, wide);
  DEF_FIELD(4, 4, single_via_field);
  DEF_BIT(1, off_bit);
  DEF_BIT(0, on_bit);

  static auto Get() { return hwreg::RegisterAddr<MixedReg>(0x04); }
};

class Full64Reg : public hwreg::RegisterBase<Full64Reg, uint64_t, hwreg::EnablePrinter> {
 public:
  DEF_FIELD(63, 0, full);

  static auto Get() { return hwreg::RegisterAddr<Full64Reg>(0x00); }
};

class SparseReg : public hwreg::RegisterBase<SparseReg, uint32_t, hwreg::EnablePrinter> {
 public:
  // Bits 31..24 are undefined.
  DEF_FIELD(19, 16, mid_field);
  DEF_RSVDZ_FIELD(11, 8);
  DEF_RSVDZ_BIT(2);
  DEF_BIT(0, low_bit);

  static auto Get() { return hwreg::RegisterAddr<SparseReg>(0x00); }
};

enum class TestMode : uint8_t {
  kIdle = 0,
  kActive = 2,
};

enum class TestToggle : uint8_t {
  kOff = 0,
  kOn = 1,
};

class EnumReg : public hwreg::RegisterBase<EnumReg, uint32_t, hwreg::EnablePrinter> {
 public:
  DEF_ENUM_FIELD(TestMode, 3, 2, mode);
  DEF_ENUM_FIELD(TestToggle, 0, 0, toggle);

  static auto Get() { return hwreg::RegisterAddr<EnumReg>(0x00); }
};

class EmptyReg : public hwreg::RegisterBase<EmptyReg, uint32_t, hwreg::EnablePrinter> {
 public:
  static auto Get() { return hwreg::RegisterAddr<EmptyReg>(0x00); }
};

class MultiBitRawFieldReg
    : public hwreg::RegisterBase<MultiBitRawFieldReg, uint32_t, hwreg::EnablePrinter> {
 public:
  DEF_FIELD(15, 8, other);
  DEF_FIELD(7, 0, raw);

  static auto Get() { return hwreg::RegisterAddr<MultiBitRawFieldReg>(0x00); }
};

class OneBitRawFieldReg
    : public hwreg::RegisterBase<OneBitRawFieldReg, uint32_t, hwreg::EnablePrinter> {
 public:
  DEF_BIT(0, raw);

  static auto Get() { return hwreg::RegisterAddr<OneBitRawFieldReg>(0x00); }
};

class TestI2cReg : public hwreg::I2cRegisterBase<TestI2cReg, uint8_t, sizeof(uint8_t), void,
                                                 hwreg::EnablePrinter> {
 public:
  DEF_BIT(7, enabled);
  DEF_FIELD(3, 0, mode);

  static auto Get() { return hwreg::I2cRegisterAddr<TestI2cReg>(0x10); }
};

// Recursively verifies that |hierarchy| matches |expected| with strict Inspect property types:
// JSON booleans match PropertyFormat::kBool and JSON numbers match PropertyFormat::kUint.
// NOLINTNEXTLINE(misc-no-recursion): Test-only code, recursion is acceptable here.
testing::AssertionResult MatchesNodeJson(const inspect::Hierarchy& hierarchy,
                                         const rapidjson::Value& expected,
                                         const std::string& path) {
  if (!expected.IsObject()) {
    return testing::AssertionFailure() << path << ": expected JSON object";
  }

  const auto& props = hierarchy.node().properties();
  const auto& children = hierarchy.children();

  std::unordered_map<std::string_view, const inspect::PropertyValue*> prop_map;
  for (const auto& prop : props) {
    if (!prop_map.emplace(prop.name(), &prop).second) {
      return testing::AssertionFailure()
             << path << ": duplicate Inspect property '" << prop.name() << "'";
    }
  }

  std::unordered_map<std::string_view, const inspect::Hierarchy*> child_map;
  for (const auto& child : children) {
    if (!child_map.emplace(child.name(), &child).second) {
      return testing::AssertionFailure()
             << path << ": duplicate Inspect child '" << child.name() << "'";
    }
    if (prop_map.contains(child.name())) {
      return testing::AssertionFailure()
             << path << ": name '" << child.name() << "' used by both property and child";
    }
  }

  const size_t actual_count = props.size() + children.size();
  if (expected.MemberCount() != actual_count) {
    return testing::AssertionFailure()
           << path << ": expected " << expected.MemberCount() << " entries, got " << actual_count
           << " (" << props.size() << " properties, " << children.size() << " children)";
  }

  for (auto it = expected.MemberBegin(); it != expected.MemberEnd(); ++it) {
    std::string_view key(it->name.GetString(), it->name.GetStringLength());
    std::string entry_path = path + "/" + std::string(key);
    const rapidjson::Value& val = it->value;

    if (val.IsObject()) {
      auto child_it = child_map.find(key);
      if (child_it == child_map.end()) {
        return testing::AssertionFailure() << entry_path << ": missing Inspect child node";
      }
      testing::AssertionResult sub = MatchesNodeJson(*child_it->second, val, entry_path);
      if (!sub) {
        return sub;
      }
    } else if (val.IsBool()) {
      auto prop_it = prop_map.find(key);
      if (prop_it == prop_map.end()) {
        return testing::AssertionFailure() << entry_path << ": missing Inspect Bool property";
      }
      const inspect::PropertyValue& prop = *prop_it->second;
      if (prop.format() != inspect::PropertyFormat::kBool ||
          !prop.Contains<inspect::BoolPropertyValue>()) {
        return testing::AssertionFailure() << entry_path << ": Inspect property is not a Bool";
      }
      const bool actual = prop.Get<inspect::BoolPropertyValue>().value();
      if (actual != val.GetBool()) {
        return testing::AssertionFailure()
               << entry_path << ": expected " << (val.GetBool() ? "true" : "false") << ", got "
               << (actual ? "true" : "false");
      }
    } else if (val.IsUint64()) {
      auto prop_it = prop_map.find(key);
      if (prop_it == prop_map.end()) {
        return testing::AssertionFailure() << entry_path << ": missing Inspect Uint property";
      }
      const inspect::PropertyValue& prop = *prop_it->second;
      if (prop.format() != inspect::PropertyFormat::kUint ||
          !prop.Contains<inspect::UintPropertyValue>()) {
        return testing::AssertionFailure() << entry_path << ": Inspect property is not a Uint";
      }
      const uint64_t actual = prop.Get<inspect::UintPropertyValue>().value();
      if (actual != val.GetUint64()) {
        return testing::AssertionFailure()
               << entry_path << ": expected " << val.GetUint64() << ", got " << actual;
      }
    } else {
      return testing::AssertionFailure() << entry_path << ": unsupported JSON value type in golden";
    }
  }

  return testing::AssertionSuccess();
}

testing::AssertionResult MatchesGoldenJson(const inspect::Hierarchy& hierarchy,
                                           const rapidjson::Value& doc) {
  if (!doc.IsObject() || doc.MemberCount() != 1) {
    return testing::AssertionFailure()
           << "Golden JSON must be a single-key object containing the root node";
  }
  auto it = doc.MemberBegin();
  std::string_view root_name(it->name.GetString(), it->name.GetStringLength());
  if (root_name != hierarchy.name()) {
    return testing::AssertionFailure()
           << "Expected root name '" << root_name << "', got '" << hierarchy.name() << "'";
  }
  return MatchesNodeJson(hierarchy, it->value, std::string(root_name));
}

inspect::Hierarchy ReadHierarchy(const inspect::Inspector& inspector) {
  auto result = inspect::ReadFromVmo(inspector.DuplicateVmo());
  if (!result.is_ok()) {
    ADD_FAILURE() << "inspect::ReadFromVmo failed";
    return inspect::Hierarchy();
  }
  return result.take_value();
}

// Expects that |node| has a Uint property |name| with the value |expected|.
void ExpectUint(const inspect::Hierarchy& node, const std::string& name, uint64_t expected) {
  const auto* property = node.node().get_property<inspect::UintPropertyValue>(name);
  ASSERT_NE(property, nullptr) << name;
  EXPECT_EQ(property->value(), expected) << name;
}

// Expects that |node| has a Bool property |name| with the value |expected|.
void ExpectBool(const inspect::Hierarchy& node, const std::string& name, bool expected) {
  const auto* property = node.node().get_property<inspect::BoolPropertyValue>(name);
  ASSERT_NE(property, nullptr) << name;
  EXPECT_EQ(property->value(), expected) << name;
}

TEST(HwregInspectTest, GoldenMatchesExpectedTree) {
  alignas(uint64_t) uint8_t mmio_buf[32] = {};
  hwreg::RegisterMmio mmio(mmio_buf);
  // StatusReg: undefined[31:28]=0xA, count[23:16]=42 (0x2A), rsvdz[11:8]=0x3,
  // mode[7:4]=5, error[1]=0, enabled[0]=1.
  mmio.Write<uint32_t>(0xA02A0351u, 0x00);
  // WideReg: high_flag[63]=1, undefined[62:48]=0x0001, span_value[47:16]=0x12345678,
  // low_id[15:0]=0xBEEF.
  mmio.Write<uint64_t>(0x8001'1234'5678'BEEFull, 0x08);
  // ChannelReg[0]: level=3, active=true; ChannelReg[1]: level=12, active=false.
  mmio.Write<uint32_t>(0x00000031u, 0x10);
  mmio.Write<uint32_t>(0x000000C0u, 0x14);

  inspect::Inspector inspector;
  inspect::Node& root = inspector.GetRoot();
  hwreg_inspect::Record(root, "StatusReg", StatusReg::Get().ReadFrom(&mmio));
  hwreg_inspect::Record(root, "WideReg", WideReg::Get().ReadFrom(&mmio));
  root.RecordChild("ChannelReg", [&mmio](inspect::Node& node) {
    for (uint32_t i = 0; i < 2; ++i) {
      hwreg_inspect::Record(node, std::to_string(i), ChannelReg::Get(i).ReadFrom(&mmio));
    }
  });

  std::ifstream stream("/pkg/data/golden.json");
  ASSERT_TRUE(stream.is_open()) << "Failed to open /pkg/data/golden.json";
  std::ostringstream buffer;
  buffer << stream.rdbuf();
  const std::string contents = buffer.str();

  rapidjson::Document doc;
  doc.Parse(contents.c_str(), contents.size());
  ASSERT_FALSE(doc.HasParseError())
      << rapidjson::GetParseError_En(doc.GetParseError()) << " at offset " << doc.GetErrorOffset();

  inspect::Hierarchy hierarchy = ReadHierarchy(inspector);
  EXPECT_TRUE(MatchesGoldenJson(hierarchy, doc));
}

TEST(HwregInspectTest, TypedGoldenComparisonRejectsWrongTypes) {
  {
    inspect::Inspector inspector;
    inspector.GetRoot().RecordInt("count", 5);
    rapidjson::Document doc;
    doc.Parse(R"({"root":{"count":5}})");
    ASSERT_FALSE(doc.HasParseError());
    EXPECT_FALSE(MatchesGoldenJson(ReadHierarchy(inspector), doc));
  }
  {
    inspect::Inspector inspector;
    inspector.GetRoot().RecordUint("enabled", 1);
    rapidjson::Document doc;
    doc.Parse(R"({"root":{"enabled":true}})");
    ASSERT_FALSE(doc.HasParseError());
    EXPECT_FALSE(MatchesGoldenJson(ReadHierarchy(inspector), doc));
  }
  {
    inspect::Inspector inspector;
    inspector.GetRoot().RecordUint("count", 5);
    inspector.GetRoot().RecordUint("extra", 0);
    rapidjson::Document doc;
    doc.Parse(R"({"root":{"count":5}})");
    ASSERT_FALSE(doc.HasParseError());
    EXPECT_FALSE(MatchesGoldenJson(ReadHierarchy(inspector), doc));
  }
}

TEST(HwregInspectTest, OneBitAndMultiBitFields) {
  constexpr uint32_t kValue = 0x5A00'AB11u;
  inspect::Inspector inspector;
  hwreg_inspect::Record(inspector.GetRoot(), "Mixed", MixedReg::Get().FromValue(kValue));

  inspect::Hierarchy hierarchy = ReadHierarchy(inspector);
  const inspect::Hierarchy* node = hierarchy.GetByPath({"Mixed"});
  ASSERT_NE(node, nullptr);
  ASSERT_EQ(node->node().properties().size(), 6u);

  ExpectUint(*node, "raw", kValue);
  ExpectUint(*node, "wide", 0xABu);
  // The accessor of an unshifted field returns 0x5A00'0000. Record() shifts it down like
  // every other field.
  ExpectUint(*node, "unshifted", 0x5Au);
  ExpectBool(*node, "single_via_field", true);
  ExpectBool(*node, "off_bit", false);
  ExpectBool(*node, "on_bit", true);
}

TEST(HwregInspectTest, FullWidth64BitField) {
  constexpr uint64_t kValue = std::numeric_limits<uint64_t>::max();
  inspect::Inspector inspector;
  hwreg_inspect::Record(inspector.GetRoot(), "Full64", Full64Reg::Get().FromValue(kValue));

  inspect::Hierarchy hierarchy = ReadHierarchy(inspector);
  const inspect::Hierarchy* node = hierarchy.GetByPath({"Full64"});
  ASSERT_NE(node, nullptr);
  ASSERT_EQ(node->node().properties().size(), 2u);
  ExpectUint(*node, "raw", kValue);
  ExpectUint(*node, "full", kValue);
}

TEST(HwregInspectTest, ReservedFieldsSkippedAndUndefinedBitsOnlyInRaw) {
  // Set undefined bits (0xFF000000), RsvdZ field (0x00000F00), and RsvdZ bit (0x00000004).
  constexpr uint32_t kValue = 0xFF07'0F05u;
  inspect::Inspector inspector;
  hwreg_inspect::Record(inspector.GetRoot(), "Sparse", SparseReg::Get().FromValue(kValue));

  inspect::Hierarchy hierarchy = ReadHierarchy(inspector);
  const inspect::Hierarchy* node = hierarchy.GetByPath({"Sparse"});
  ASSERT_NE(node, nullptr);
  // Expect "raw", "mid_field", and "low_bit", with reserved-zero and undefined bits omitted.
  ASSERT_EQ(node->node().properties().size(), 3u);

  ExpectUint(*node, "raw", kValue);
  ExpectUint(*node, "mid_field", 7u);
  ExpectBool(*node, "low_bit", true);
}

TEST(HwregInspectTest, EnumFieldsRecordedByBitWidth) {
  EnumReg reg = EnumReg::Get().FromValue(0).set_mode(TestMode::kActive).set_toggle(TestToggle::kOn);
  inspect::Inspector inspector;
  hwreg_inspect::Record(inspector.GetRoot(), "EnumReg", reg);

  inspect::Hierarchy hierarchy = ReadHierarchy(inspector);
  const inspect::Hierarchy* node = hierarchy.GetByPath({"EnumReg"});
  ASSERT_NE(node, nullptr);
  ASSERT_EQ(node->node().properties().size(), 3u);

  ExpectUint(*node, "raw", 0x09u);
  ExpectUint(*node, "mode", std::to_underlying(TestMode::kActive));
  ExpectBool(*node, "toggle", true);
}

TEST(HwregInspectTest, EmptyRegisterRecordsOnlyRaw) {
  inspect::Inspector inspector;
  hwreg_inspect::Record(inspector.GetRoot(), "Empty", EmptyReg::Get().FromValue(0xDEADBEEFu));

  inspect::Hierarchy hierarchy = ReadHierarchy(inspector);
  const inspect::Hierarchy* node = hierarchy.GetByPath({"Empty"});
  ASSERT_NE(node, nullptr);
  ASSERT_EQ(node->node().properties().size(), 1u);

  ExpectUint(*node, "raw", 0xDEADBEEFu);
}

TEST(HwregInspectTest, FieldNamedRawIsSkipped) {
  inspect::Inspector inspector;
  hwreg_inspect::Record(inspector.GetRoot(), "MultiRaw",
                        MultiBitRawFieldReg::Get().FromValue(0x0000'1234u));
  hwreg_inspect::Record(inspector.GetRoot(), "BitRaw",
                        OneBitRawFieldReg::Get().FromValue(0x0000'0003u));

  inspect::Hierarchy hierarchy = ReadHierarchy(inspector);

  const inspect::Hierarchy* multi_node = hierarchy.GetByPath({"MultiRaw"});
  ASSERT_NE(multi_node, nullptr);
  ASSERT_EQ(multi_node->node().properties().size(), 2u);
  ExpectUint(*multi_node, "raw", 0x0000'1234u);
  ExpectUint(*multi_node, "other", 0x12u);

  const inspect::Hierarchy* bit_node = hierarchy.GetByPath({"BitRaw"});
  ASSERT_NE(bit_node, nullptr);
  ASSERT_EQ(bit_node->node().properties().size(), 1u);
  ExpectUint(*bit_node, "raw", 0x0000'0003u);
}

TEST(HwregInspectTest, I2cRegisterBaseCompilesAndRecords) {
  TestI2cReg reg = TestI2cReg::Get().FromValue(0x8Au);
  inspect::Inspector inspector;
  hwreg_inspect::Record(inspector.GetRoot(), "I2cReg", reg);

  inspect::Hierarchy hierarchy = ReadHierarchy(inspector);
  const inspect::Hierarchy* node = hierarchy.GetByPath({"I2cReg"});
  ASSERT_NE(node, nullptr);
  ASSERT_EQ(node->node().properties().size(), 3u);

  ExpectUint(*node, "raw", 0x8Au);
  ExpectBool(*node, "enabled", true);
  ExpectUint(*node, "mode", 0x0Au);
}

TEST(HwregInspectTest, RecordUsesSingleAtomicUpdate) {
  auto read_generation = [](const zx::vmo& vmo, uint64_t* out) {
    uint8_t header[16] = {};
    ASSERT_EQ(vmo.read(header, 0, sizeof(header)), ZX_OK);
    // Inspect VMO header block: bytes [4..8) are "INSP", bytes [8..16) are the
    // generation counter.
    ASSERT_EQ(std::memcmp(header + 4, "INSP", 4), 0);
    std::memcpy(out, header + 8, sizeof(*out));
  };

  inspect::Inspector inspector;
  zx::vmo vmo = inspector.DuplicateVmo();

  uint64_t gen_before = 0;
  read_generation(vmo, &gen_before);
  ASSERT_FALSE(HasFatalFailure());

  alignas(uint64_t) uint8_t mmio_buf[32] = {};
  hwreg::RegisterMmio mmio(mmio_buf);
  mmio.Write<uint32_t>(0xA02A0351u, 0x00);
  hwreg_inspect::Record(inspector.GetRoot(), "StatusReg", StatusReg::Get().ReadFrom(&mmio));

  uint64_t gen_after = 0;
  read_generation(vmo, &gen_after);
  ASSERT_FALSE(HasFatalFailure());

  // One AtomicUpdate increments the generation once on entry and once on exit.
  EXPECT_EQ(gen_after, gen_before + 2u);
}

TEST(HwregInspectTest, RecordHandlesNoOpParentAndFullVmo) {
  alignas(uint64_t) uint8_t mmio_buf[32] = {};
  hwreg::RegisterMmio mmio(mmio_buf);
  StatusReg reg = StatusReg::Get().ReadFrom(&mmio);

  inspect::Node noop_parent;
  hwreg_inspect::Record(noop_parent, "NoOp", reg);

  inspect::Inspector small_inspector(inspect::InspectSettings{.maximum_size = 4096});
  inspect::Node& root = small_inspector.GetRoot();
  for (int i = 0; i < 512; ++i) {
    hwreg_inspect::Record(root, "r" + std::to_string(i), reg);
  }
  inspect::Hierarchy hierarchy = ReadHierarchy(small_inspector);
  EXPECT_GT(hierarchy.children().size(), 0u);
  EXPECT_LT(hierarchy.children().size(), 512u);
}

}  // namespace
