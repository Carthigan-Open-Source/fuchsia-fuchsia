// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/mapped-vmo-file.h>
#include <zircon/errors.h>
#include <zircon/rights.h>
#include <zircon/syscalls.h>

#include <gtest/gtest.h>

namespace {

constexpr std::string_view kContents = "file contents";

TEST(ElfldltlMappedVmoFileTests, Basic) {
  zx::vmo vmo;
  ASSERT_EQ(zx::vmo::create(kContents.size(), 0, &vmo), ZX_OK);
  ASSERT_EQ(vmo.write(kContents.data(), 0, kContents.size()), ZX_OK);

  elfldltl::MappedVmoFile vmofile;
  ASSERT_TRUE(vmofile.Init(vmo.borrow()).is_ok());

  // The VMO handle is not used by reading below, so it can be closed.
  vmo.reset();

  {
    // Test move-construction and move-assignment.
    elfldltl::MappedVmoFile moved_vmofile(std::move(vmofile));
    vmofile = std::move(moved_vmofile);
  }

  auto res =
      vmofile.ReadArrayFromFile<char>(0, elfldltl::NoArrayFromFile<char>(), kContents.size());
  ASSERT_TRUE(res);
  std::string_view sv{res->data(), res->size()};
  EXPECT_EQ(sv, kContents);

  // Test that moving then destroying works.
  elfldltl::MappedVmoFile moved_vmofile(std::move(vmofile));
}

TEST(ElfldltlMappedVmoFileTests, MoveAssignIntoDefaultConstructed) {
  zx::vmo vmo;
  ASSERT_EQ(zx::vmo::create(kContents.size(), 0, &vmo), ZX_OK);
  ASSERT_EQ(vmo.write(kContents.data(), 0, kContents.size()), ZX_OK);

  elfldltl::MappedVmoFile vmofile;
  ASSERT_TRUE(vmofile.Init(vmo.borrow()).is_ok());

  // Move-assign into a default-constructed instance (whose vmar_ was initially
  // invalid) and destroy it while it holds the live mapping.
  elfldltl::MappedVmoFile fresh_target;
  fresh_target = std::move(vmofile);
  auto moved_res =
      fresh_target.ReadArrayFromFile<char>(0, elfldltl::NoArrayFromFile<char>(), kContents.size());
  ASSERT_TRUE(moved_res);
  EXPECT_EQ((std::string_view{moved_res->data(), moved_res->size()}), kContents);
}

TEST(ElfldltlMappedVmoFileTests, InitMutableMoveSwapsBase) {
  const size_t page_size = zx_system_get_page_size();
  zx::vmo vmo1;
  zx::vmo vmo2;
  ASSERT_EQ(zx::vmo::create(page_size, 0, &vmo1), ZX_OK);
  ASSERT_EQ(zx::vmo::create(page_size, 0, &vmo2), ZX_OK);

  elfldltl::MappedVmoFile file1;
  elfldltl::MappedVmoFile file2;
  ASSERT_TRUE(file1.InitMutable(vmo1.borrow(), page_size, 0x1000).is_ok());
  ASSERT_TRUE(file2.InitMutable(vmo2.borrow(), page_size, 0x5000).is_ok());
  EXPECT_EQ(file1.base(), 0x1000u);
  EXPECT_EQ(file2.base(), 0x5000u);

  file1 = std::move(file2);
  EXPECT_EQ(file1.base(), 0x5000u);
  EXPECT_EQ(file2.base(), 0x1000u);  // NOLINT(bugprone-use-after-move)
}

TEST(ElfldltlMappedVmoFileTests, BadVmo) {
  zx::vmo vmo, no_rights_vmo;
  ASSERT_EQ(zx::vmo::create(kContents.size(), 0, &vmo), ZX_OK);
  ASSERT_EQ(vmo.duplicate(ZX_RIGHT_NONE, &no_rights_vmo), ZX_OK);

  elfldltl::MappedVmoFile vmofile;
  auto result = vmofile.Init(no_rights_vmo.borrow());
  ASSERT_TRUE(result.is_error());
  EXPECT_EQ(result.error_value(), ZX_ERR_ACCESS_DENIED);
}

}  // namespace
