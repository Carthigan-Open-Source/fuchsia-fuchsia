// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/driver/component/cpp/internal/start_args.h>
#include <lib/driver/component/cpp/internal/symbols.h>
#include <lib/zx/eventpair.h>

#include <gtest/gtest.h>

namespace fdf {
using namespace fuchsia_driver_framework;
}  // namespace fdf

namespace fdata = fuchsia_data;
namespace frunner = fuchsia_component_runner;

TEST(StartArgsTest, SymbolValueWire) {
  fidl::Arena arena;
  fidl::VectorView<fdf::wire::NodeSymbol> symbol_entries(arena, 1);
  symbol_entries[0].Allocate(arena);
  symbol_entries[0].set_name(arena, "sym").set_address(arena, 0xfeed);
  fdf::wire::DriverStartArgs args(arena);
  args.set_symbols(arena, symbol_entries);

  EXPECT_EQ(0xfeedu, *fdf_internal::SymbolValue<zx_vaddr_t>(args, "sym"));
  EXPECT_EQ(ZX_ERR_NOT_FOUND, fdf_internal::SymbolValue<zx_vaddr_t>(args, "unknown").error_value());
}

TEST(StartArgsTest, SymbolValue) {
  std::vector<fdf::NodeSymbol> symbol_entries(1);
  symbol_entries[0] = fdf::NodeSymbol({
      .name = "sym",
      .address = 0xfeed,
  });

  EXPECT_EQ(0xfeedu, *fdf_internal::SymbolValue<zx_vaddr_t>(symbol_entries, "sym"));
  EXPECT_EQ(ZX_ERR_NOT_FOUND,
            fdf_internal::SymbolValue<zx_vaddr_t>(symbol_entries, "unknown").error_value());
}

TEST(StartArgsTest, ProgramValueWire) {
  fidl::Arena arena;
  fidl::VectorView<fdata::wire::DictionaryEntry> program_entries(arena, 3);
  program_entries[0].key.Set(arena, "key-for-str");
  program_entries[0].value = fdata::wire::DictionaryValue::WithStr(arena, "value-for-str");
  program_entries[1].key.Set(arena, "key-for-strvec");
  program_entries[1].value = fdata::wire::DictionaryValue::WithStrVec(arena);
  program_entries[2].key.Set(arena, "k");
  program_entries[2].value = fdata::wire::DictionaryValue::WithStr(arena, "short");
  fdata::wire::Dictionary program(arena);
  program.set_entries(arena, std::move(program_entries));

  EXPECT_EQ("value-for-str", *fdf_internal::ProgramValue(program, "key-for-str"));
  EXPECT_EQ(ZX_ERR_WRONG_TYPE, fdf_internal::ProgramValue(program, "key-for-strvec").error_value());
  EXPECT_EQ(ZX_ERR_NOT_FOUND, fdf_internal::ProgramValue(program, "key-for-st").error_value());
  EXPECT_EQ(ZX_ERR_NOT_FOUND, fdf_internal::ProgramValue(program, "key-unkown").error_value());

  fdata::wire::Dictionary empty_program;
  EXPECT_EQ(ZX_ERR_NOT_FOUND, fdf_internal::ProgramValue(empty_program, "").error_value());
}

TEST(StartArgsTest, ProgramValue) {
  std::vector<fdata::DictionaryEntry> program_entries(3);
  program_entries[0] = fdata::DictionaryEntry(
      "key-for-str", std::make_unique<fuchsia_data::DictionaryValue>(
                         fuchsia_data::DictionaryValue::WithStr("value-for-str")));

  program_entries[1] =
      fdata::DictionaryEntry("key-for-strvec", std::make_unique<fuchsia_data::DictionaryValue>(
                                                   fuchsia_data::DictionaryValue::WithStrVec({})));
  program_entries[2] = fdata::DictionaryEntry("key-for-null", nullptr);

  auto program = fdata::Dictionary({
      .entries = std::move(program_entries),
  });

  EXPECT_EQ("value-for-str", *fdf_internal::ProgramValue(program, "key-for-str"));
  EXPECT_EQ(ZX_ERR_WRONG_TYPE, fdf_internal::ProgramValue(program, "key-for-strvec").error_value());
  EXPECT_EQ(ZX_ERR_WRONG_TYPE, fdf_internal::ProgramValue(program, "key-for-null").error_value());
  EXPECT_EQ(ZX_ERR_NOT_FOUND, fdf_internal::ProgramValue(program, "key-unkown").error_value());

  fdata::Dictionary empty_program;
  EXPECT_EQ(ZX_ERR_NOT_FOUND, fdf_internal::ProgramValue(empty_program, "").error_value());
}

TEST(StartArgsTest, ProgramValueAsVectorWire) {
  fidl::Arena arena;
  fidl::VectorView<fdata::wire::DictionaryEntry> program_entries(arena, 3);
  program_entries[0].key.Set(arena, "key-for-str");
  program_entries[0].value = fdata::wire::DictionaryValue::WithStr(arena, "value-for-str");

  fidl::StringView strs[]{
      fidl::StringView{"test"},
      fidl::StringView{"test2"},
  };
  program_entries[1].key.Set(arena, "key-for-strvec");
  program_entries[1].value = fdata::wire::DictionaryValue::WithStrVec(
      arena, fidl::VectorView<fidl::StringView>::FromExternal(strs));
  program_entries[2].key.Set(arena, "k");
  program_entries[2].value = fdata::wire::DictionaryValue::WithStr(arena, "short");

  fdata::wire::Dictionary program(arena);
  program.set_entries(arena, std::move(program_entries));

  auto values = fdf_internal::ProgramValueAsVector(program, "key-for-strvec");
  ASSERT_EQ(ZX_OK, values.status_value());
  EXPECT_EQ(2lu, values->size());
  std::sort(values->begin(), values->end());
  EXPECT_EQ("test", (*values)[0]);
  EXPECT_EQ("test2", (*values)[1]);

  EXPECT_EQ(ZX_ERR_WRONG_TYPE,
            fdf_internal::ProgramValueAsVector(program, "key-for-str").error_value());
  EXPECT_EQ(ZX_ERR_NOT_FOUND,
            fdf_internal::ProgramValueAsVector(program, "key-for-strv").error_value());
  EXPECT_EQ(ZX_ERR_NOT_FOUND,
            fdf_internal::ProgramValueAsVector(program, "key-unkown").error_value());

  fdata::wire::Dictionary empty_program;
  EXPECT_EQ(ZX_ERR_NOT_FOUND, fdf_internal::ProgramValueAsVector(empty_program, "").error_value());
}

TEST(StartArgsTest, ProgramValueAsVector) {
  std::vector<fdata::DictionaryEntry> program_entries(3);
  program_entries[0] = fdata::DictionaryEntry(
      "key-for-str", std::make_unique<fuchsia_data::DictionaryValue>(
                         fuchsia_data::DictionaryValue::WithStr("value-for-str")));

  program_entries[1] = fdata::DictionaryEntry(
      "key-for-strvec",
      std::make_unique<fuchsia_data::DictionaryValue>(fuchsia_data::DictionaryValue::WithStrVec({
          "test",
          "test2",
      })));
  program_entries[2] = fdata::DictionaryEntry("key-for-null", nullptr);

  fdata::Dictionary program({
      .entries = std::move(program_entries),
  });

  auto values = fdf_internal::ProgramValueAsVector(program, "key-for-strvec");
  ASSERT_EQ(ZX_OK, values.status_value());
  EXPECT_EQ(2lu, values->size());
  std::sort(values->begin(), values->end());
  EXPECT_EQ("test", (*values)[0]);
  EXPECT_EQ("test2", (*values)[1]);

  EXPECT_EQ(ZX_ERR_WRONG_TYPE,
            fdf_internal::ProgramValueAsVector(program, "key-for-str").error_value());
  EXPECT_EQ(ZX_ERR_WRONG_TYPE,
            fdf_internal::ProgramValueAsVector(program, "key-for-null").error_value());
  EXPECT_EQ(ZX_ERR_NOT_FOUND,
            fdf_internal::ProgramValueAsVector(program, "key-unkown").error_value());

  fdata::Dictionary empty_program;
  EXPECT_EQ(ZX_ERR_NOT_FOUND, fdf_internal::ProgramValueAsVector(empty_program, "").error_value());
}

TEST(StartArgsTest, ProgramValueAsObjVectorWire) {
  fidl::Arena arena;
  fidl::VectorView<fdata::wire::DictionaryEntry> inner_entries(arena, 1);
  inner_entries[0].key.Set(arena, "inner");
  inner_entries[0].value = fdata::wire::DictionaryValue::WithStr(arena, "val");
  fdata::wire::Dictionary inner_dict(arena);
  inner_dict.set_entries(arena, std::move(inner_entries));
  fdata::wire::Dictionary objs[]{inner_dict};

  fidl::VectorView<fdata::wire::DictionaryEntry> program_entries(arena, 3);
  program_entries[0].key.Set(arena, "key-for-str");
  program_entries[0].value = fdata::wire::DictionaryValue::WithStr(arena, "value-for-str");
  program_entries[1].key.Set(arena, "key-for-objvec");
  program_entries[1].value = fdata::wire::DictionaryValue::WithObjVec(
      arena, fidl::VectorView<fdata::wire::Dictionary>::FromExternal(objs));
  program_entries[2].key.Set(arena, "k");
  program_entries[2].value = fdata::wire::DictionaryValue::WithStr(arena, "short");

  fdata::wire::Dictionary program(arena);
  program.set_entries(arena, std::move(program_entries));

  auto values = fdf_internal::ProgramValueAsObjVector(program, "key-for-objvec");
  ASSERT_EQ(ZX_OK, values.status_value());
  ASSERT_EQ(1lu, values->size());
  EXPECT_EQ("val", *fdf_internal::ProgramValue((*values)[0], "inner"));

  EXPECT_EQ(ZX_ERR_WRONG_TYPE,
            fdf_internal::ProgramValueAsObjVector(program, "key-for-str").error_value());
  EXPECT_EQ(ZX_ERR_NOT_FOUND,
            fdf_internal::ProgramValueAsObjVector(program, "key-for-obj").error_value());
  EXPECT_EQ(ZX_ERR_NOT_FOUND,
            fdf_internal::ProgramValueAsObjVector(program, "key-unknown").error_value());

  fdata::wire::Dictionary empty_program;
  EXPECT_EQ(ZX_ERR_NOT_FOUND,
            fdf_internal::ProgramValueAsObjVector(empty_program, "").error_value());
}

TEST(StartArgsTest, ProgramValueAsObjVector) {
  std::vector<fdata::DictionaryEntry> inner_entries;
  inner_entries.emplace_back("inner", std::make_unique<fuchsia_data::DictionaryValue>(
                                          fuchsia_data::DictionaryValue::WithStr("val")));
  std::vector<fdata::Dictionary> objs;
  objs.push_back(fdata::Dictionary({.entries = std::move(inner_entries)}));

  std::vector<fdata::DictionaryEntry> program_entries(3);
  program_entries[0] = fdata::DictionaryEntry(
      "key-for-str", std::make_unique<fuchsia_data::DictionaryValue>(
                         fuchsia_data::DictionaryValue::WithStr("value-for-str")));
  program_entries[1] = fdata::DictionaryEntry(
      "key-for-objvec", std::make_unique<fuchsia_data::DictionaryValue>(
                            fuchsia_data::DictionaryValue::WithObjVec(std::move(objs))));
  program_entries[2] = fdata::DictionaryEntry("key-for-null", nullptr);

  fdata::Dictionary program({
      .entries = std::move(program_entries),
  });

  auto values = fdf_internal::ProgramValueAsObjVector(program, "key-for-objvec");
  ASSERT_EQ(ZX_OK, values.status_value());
  ASSERT_EQ(1lu, values->size());
  EXPECT_EQ("val", *fdf_internal::ProgramValue((*values)[0], "inner"));

  EXPECT_EQ(ZX_ERR_WRONG_TYPE,
            fdf_internal::ProgramValueAsObjVector(program, "key-for-str").error_value());
  EXPECT_EQ(ZX_ERR_WRONG_TYPE,
            fdf_internal::ProgramValueAsObjVector(program, "key-for-null").error_value());
  EXPECT_EQ(ZX_ERR_NOT_FOUND,
            fdf_internal::ProgramValueAsObjVector(program, "key-unknown").error_value());

  fdata::Dictionary empty_program;
  EXPECT_EQ(ZX_ERR_NOT_FOUND,
            fdf_internal::ProgramValueAsObjVector(empty_program, "").error_value());
}

TEST(StartArgsTest, NsValueWire) {
  auto svc_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
  auto short_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
  zx_handle_t client_handle = svc_endpoints.client.handle()->get();
  fidl::Arena arena;
  fidl::VectorView<frunner::wire::ComponentNamespaceEntry> ns_entries(arena, 2);
  ns_entries[0].Allocate(arena);
  ns_entries[0].set_path(arena, "/svc").set_directory(std::move(svc_endpoints.client));
  ns_entries[1].Allocate(arena);
  ns_entries[1].set_path(arena, "/a").set_directory(std::move(short_endpoints.client));

  auto svc = fdf_internal::NsValue(ns_entries, "/svc");
  ASSERT_EQ(ZX_OK, svc.status_value());
  ASSERT_EQ(svc->handle()->get(), client_handle);

  EXPECT_EQ(ZX_ERR_NOT_FOUND, fdf_internal::NsValue(ns_entries, "/sv").error_value());

  auto pkg = fdf_internal::NsValue(ns_entries, "/pkg");
  EXPECT_EQ(ZX_ERR_NOT_FOUND, pkg.error_value());
}

TEST(StartArgsTest, NsValue) {
  auto [client_end, _] = fidl::Endpoints<fuchsia_io::Directory>::Create();
  zx_handle_t client_handle = client_end.handle()->get();
  std::vector<frunner::ComponentNamespaceEntry> ns_entries(1);
  ns_entries[0] = frunner::ComponentNamespaceEntry({
      .path = "/svc",
      .directory = std::move(client_end),
  });

  auto svc = fdf_internal::NsValue(ns_entries, "/svc");
  ASSERT_EQ(svc->handle()->get(), client_handle);

  auto pkg = fdf_internal::NsValue(ns_entries, "/pkg");
  EXPECT_EQ(ZX_ERR_NOT_FOUND, pkg.error_value());
}
