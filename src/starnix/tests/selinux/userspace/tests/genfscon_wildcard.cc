// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <errno.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include <string>
#include <string_view>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/starnix/tests/selinux/userspace/util.h"
#include "src/starnix/tests/syscalls/cpp/syscall_matchers.h"
#include "src/starnix/tests/syscalls/cpp/test_helper.h"

extern std::string GetTestPolicyName() { return "genfscon_wildcard_policy"; }

namespace {

constexpr char kDefaultLabel[] = "system_u:object_r:unconfined_t:s0";
constexpr char kPrefixLabel[] = "system_u:object_r:test_genfscon_wildcard_prefix_t:s0";
constexpr char kStarLeafLabel[] = "system_u:object_r:test_genfscon_wildcard_star_leaf_t:s0";
constexpr char kQmarkLabel[] = "system_u:object_r:test_genfscon_wildcard_qmark_t:s0";
constexpr char kComboLabel[] = "system_u:object_r:test_genfscon_wildcard_combo_t:s0";
constexpr char kBracketLabel[] = "system_u:object_r:test_genfscon_wildcard_bracket_t:s0";
constexpr char kEscapeLabel[] = "system_u:object_r:test_genfscon_wildcard_escape_t:s0";
constexpr char kWakeupLabel[] = "system_u:object_r:test_genfscon_wildcard_wakeup_t:s0";
constexpr char kParentLabel[] = "system_u:object_r:test_genfscon_wildcard_parent_t:s0";
constexpr char kWakeupOverrideLabel[] =
    "system_u:object_r:test_genfscon_wildcard_wakeup_override_t:s0";
constexpr char kShadowedParentLabel[] =
    "system_u:object_r:test_genfscon_wildcard_shadowed_parent_t:s0";
constexpr char kPrec1WcLabel[] = "system_u:object_r:test_genfscon_wildcard_prec1_wc_t:s0";
constexpr char kPrec2LitLabel[] = "system_u:object_r:test_genfscon_wildcard_prec2_lit_t:s0";
constexpr char kPrec2WcLabel[] = "system_u:object_r:test_genfscon_wildcard_prec2_wc_t:s0";
constexpr char kPrec3LongWcLabel[] = "system_u:object_r:test_genfscon_wildcard_prec3_long_wc_t:s0";
constexpr char kTypedDirLabel[] = "system_u:object_r:test_genfscon_wildcard_typed_dir_t:s0";
constexpr char kTypedFileLabel[] = "system_u:object_r:test_genfscon_wildcard_typed_file_t:s0";

class GenfsconWildcardTest : public IsolatedMountNamespaceTest {
 protected:
  void SetUp() override {
    IsolatedMountNamespaceTest::SetUp();

    constexpr char kPolicyCap[] = "genfs_seclabel_wildcard";
    // TODO(https://fxbug.dev/515346567): Remove once the Linux host tests run on a kernel that
    // supports `genfs_seclabel_wildcard`.
    if (!test_helper::IsStarnix() && !IsPolicyCapSupported(kPolicyCap)) {
      GTEST_SKIP() << "genfs_seclabel_wildcard policy capability not supported by kernel";
    }
    ASSERT_TRUE(IsPolicyCapSupported(kPolicyCap));
    ASSERT_TRUE(IsPolicyCapEnabled(kPolicyCap));

    root_path_ = temp_dir_.path() + "/cgroup2_mnt";
    ASSERT_THAT(mkdir(root_path_.c_str(), 0755), SyscallSucceeds());

    // Note: `IsolatedMountNamespaceTest` isolates the mount namespace, not the cgroup v2
    // hierarchy. Like `cgroupfs.cc`, tests run sequentially in an isolated VM/container and
    // create disjoint top-level paths directly under the cgroup v2 root (cleaned up in
    // `TearDown()`) so `genfscon` patterns remain anchored at `/` without leading wildcards.
    mount_ = ASSERT_RESULT_SUCCESS_AND_RETURN(
        test_helper::ScopedMount::Mount("none", root_path_, "cgroup2", 0, ""));
  }

  void TearDown() override {
    // cgroup v2 hierarchy state outlives the mount, so remove directories in reverse order.
    for (auto it = created_dirs_.rbegin(); it != created_dirs_.rend(); ++it) {
      EXPECT_THAT(rmdir(it->c_str()), SyscallSucceeds()) << "rmdir failed for " << *it;
    }
    created_dirs_.clear();
    IsolatedMountNamespaceTest::TearDown();
  }

  // Creates a directory and any missing parents under `root_path_`, recording each created
  // directory for teardown cleanup, and returns the full path.
  std::string MakeDir(std::string_view rel_path) {
    std::string current = root_path_;
    size_t pos = 0;
    while (pos < rel_path.size()) {
      if (rel_path[pos] == '/') {
        ++pos;
        continue;
      }
      size_t next = rel_path.find('/', pos);
      std::string_view component =
          next == std::string_view::npos ? rel_path.substr(pos) : rel_path.substr(pos, next - pos);
      current.push_back('/');
      current.append(component);
      if (mkdir(current.c_str(), 0755) == 0) {
        created_dirs_.push_back(current);
      } else {
        const int err = errno;
        EXPECT_EQ(err, EEXIST) << "mkdir failed for " << current << ": " << strerror(err);
        if (err != EEXIST) {
          break;
        }
      }
      if (next == std::string_view::npos) {
        break;
      }
      pos = next + 1;
    }
    return current;
  }

  test_helper::ScopedTempDir temp_dir_;
  test_helper::ScopedMount mount_;
  std::string root_path_;
  std::vector<std::string> created_dirs_;
};

TEST_F(GenfsconWildcardTest, RootAndPrefixPreserved) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  EXPECT_THAT(GetLabel(root_path_), SyscallResultIsOk(kDefaultLabel));
  EXPECT_THAT(GetLabel(root_path_ + "/cgroup.procs"), SyscallResultIsOk(kDefaultLabel));

  // Verify base-policy genfscon filesystems (whose `/` rules are compiled to `/*`) remain labeled.
  EXPECT_THAT(GetLabel("/proc/cmdline"), SyscallResultIsOk(kDefaultLabel));
  EXPECT_THAT(GetLabel("/sys/fs/selinux"), SyscallResultIsOk("system_u:object_r:selinuxfs_t:s0"));

  std::string unmatched = MakeDir("/unmatched");
  EXPECT_THAT(GetLabel(unmatched), SyscallResultIsOk(kDefaultLabel));
  EXPECT_THAT(GetLabel(unmatched + "/cgroup.procs"), SyscallResultIsOk(kDefaultLabel));

  std::string prefix = MakeDir("/prefix");
  std::string prefix_child = MakeDir("/prefix/child");
  std::string prefix_sibling = MakeDir("/prefix_sibling");
  EXPECT_THAT(GetLabel(prefix), SyscallResultIsOk(kPrefixLabel));
  EXPECT_THAT(GetLabel(prefix_child), SyscallResultIsOk(kPrefixLabel));
  EXPECT_THAT(GetLabel(prefix_child + "/cgroup.procs"), SyscallResultIsOk(kPrefixLabel));
  EXPECT_THAT(GetLabel(prefix_sibling), SyscallResultIsOk(kPrefixLabel));
  // Wildcard bytes in a filesystem path do not match non-wildcard prefix rules.
  EXPECT_THAT(GetLabel(MakeDir("/p*")), SyscallResultIsOk(kDefaultLabel));
}

TEST_F(GenfsconWildcardTest, StarWildcard) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  // `*` matches zero bytes, single component, multiple components across `/`, and trailing
  // descendants via the compiler-appended `*`.
  EXPECT_THAT(GetLabel(MakeDir("/star/leaf")), SyscallResultIsOk(kStarLeafLabel));
  EXPECT_THAT(GetLabel(MakeDir("/star/a/b/c/leaf")), SyscallResultIsOk(kStarLeafLabel));
  std::string xleaf_child = MakeDir("/star/xleaf/child");
  EXPECT_THAT(GetLabel(xleaf_child), SyscallResultIsOk(kStarLeafLabel));
  EXPECT_THAT(GetLabel(xleaf_child + "/cgroup.procs"), SyscallResultIsOk(kStarLeafLabel));
  EXPECT_THAT(GetLabel(MakeDir("/star/other")), SyscallResultIsOk(kDefaultLabel));
  // Wildcard bytes in the filesystem path itself are treated literally.
  EXPECT_THAT(GetLabel(MakeDir("/star/other*")), SyscallResultIsOk(kDefaultLabel));
}

TEST_F(GenfsconWildcardTest, QuestionMarkWildcard) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  EXPECT_THAT(GetLabel(MakeDir("/qmark/axb")), SyscallResultIsOk(kQmarkLabel));
  EXPECT_THAT(GetLabel(MakeDir("/qmark/a1b") + "/cgroup.procs"), SyscallResultIsOk(kQmarkLabel));
  EXPECT_THAT(GetLabel(MakeDir("/qmark/ab")), SyscallResultIsOk(kDefaultLabel));
  EXPECT_THAT(GetLabel(MakeDir("/qmark/axxb")), SyscallResultIsOk(kDefaultLabel));
  EXPECT_THAT(GetLabel(MakeDir("/qmark/ab?")), SyscallResultIsOk(kDefaultLabel));
  // `?` matches any single byte, including `/`.
  EXPECT_THAT(GetLabel(MakeDir("/qmark/a/b")), SyscallResultIsOk(kQmarkLabel));
}

TEST_F(GenfsconWildcardTest, CombinedWildcards) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  EXPECT_THAT(GetLabel(MakeDir("/combo/bus0/usb1/eth/net")), SyscallResultIsOk(kComboLabel));
  EXPECT_THAT(GetLabel(MakeDir("/combo/usb2/net")), SyscallResultIsOk(kComboLabel));
  EXPECT_THAT(GetLabel(MakeDir("/combo/usb12/net")), SyscallResultIsOk(kDefaultLabel));
}

TEST_F(GenfsconWildcardTest, NonWildcardMetacharactersAreLiteral) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  // `[0-9]` is literal, not a glob character class.
  EXPECT_THAT(GetLabel(MakeDir("/bracket/d5")), SyscallResultIsOk(kDefaultLabel));
  EXPECT_THAT(GetLabel(MakeDir("/bracket/d[0-9]")), SyscallResultIsOk(kBracketLabel));

  // `\` is literal (not an escape), so `\?` matches `\` followed by any single character.
  EXPECT_THAT(GetLabel(MakeDir("/escape/a?b")), SyscallResultIsOk(kDefaultLabel));
  EXPECT_THAT(GetLabel(MakeDir("/escape/a\\?b")), SyscallResultIsOk(kEscapeLabel));
  EXPECT_THAT(GetLabel(MakeDir("/escape/a\\xb")), SyscallResultIsOk(kEscapeLabel));
}

TEST_F(GenfsconWildcardTest, LongestPatternPrecedence) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  EXPECT_THAT(GetLabel(MakeDir("/devices/other/wakeup")), SyscallResultIsOk(kWakeupLabel));
  // Parent directory rule is longer than `/devices/*wakeup`, so it shadows the generic wakeup rule.
  EXPECT_THAT(GetLabel(MakeDir("/devices/platform/shadowed_dev/wakeup")),
              SyscallResultIsOk(kShadowedParentLabel));
  // Redeclaring `<parent>/*wakeup` is longer than `<parent>`, so it overrides the parent rule.
  EXPECT_THAT(GetLabel(MakeDir("/devices/platform/custom_dev/power/wakeup")),
              SyscallResultIsOk(kWakeupOverrideLabel));
  EXPECT_THAT(GetLabel(MakeDir("/devices/platform/custom_dev/other")),
              SyscallResultIsOk(kParentLabel));
  // A longer wildcard pattern wins over a shorter literal pattern matching the same path.
  EXPECT_THAT(GetLabel(MakeDir("/prec3/ab")), SyscallResultIsOk(kPrec3LongWcLabel));
}

TEST_F(GenfsconWildcardTest, EqualLengthTieBreaking) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  // Among equal-length matching patterns, the first entry in binary policy order wins.
  EXPECT_THAT(GetLabel(MakeDir("/prec1/axb")), SyscallResultIsOk(kPrec1WcLabel));
  EXPECT_THAT(GetLabel(MakeDir("/prec2/a!b")), SyscallResultIsOk(kPrec2LitLabel));

  // When an earlier equal-length pattern does not match, lookup continues to later ones.
  EXPECT_THAT(GetLabel(MakeDir("/prec2/axb")), SyscallResultIsOk(kPrec2WcLabel));
}

TEST_F(GenfsconWildcardTest, ClassSpecificWildcardRules) {
  auto enforce = ScopedEnforcement::SetEnforcing();

  std::string dir = MakeDir("/typed/mynode");
  EXPECT_THAT(GetLabel(dir), SyscallResultIsOk(kTypedDirLabel));
  EXPECT_THAT(GetLabel(dir + "/cgroup.procs"), SyscallResultIsOk(kTypedFileLabel));
}

}  // namespace
