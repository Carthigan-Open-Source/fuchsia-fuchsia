// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <sys/auxv.h>

#include <array>
#include <cstdint>
#include <fstream>
#include <optional>
#include <ostream>
#include <sstream>
#include <string>
#include <string_view>

#include "gtest/gtest.h"

namespace {

#if defined(__aarch64__)
// The Linux sysroot headers (`bits/hwcap.h`) predate these AArch64 AT_HWCAP/AT_HWCAP2 capability
// bits (`arch/arm64/include/uapi/asm/hwcap.h`).
constexpr unsigned long kHwcapFp = 1UL << 0;
constexpr unsigned long kHwcapAsimd = 1UL << 1;
constexpr unsigned long kHwcapFphp = 1UL << 9;
constexpr unsigned long kHwcapAsimdhp = 1UL << 10;
constexpr unsigned long kHwcapSve = 1UL << 22;
constexpr unsigned long kHwcap2Sve2 = 1UL << 1;

constexpr std::array<std::string_view, 32> kHwcapStr = {
    "fp",      "asimd", "evtstrm", "aes",   "pmull",    "sha1",   "sha2", "crc32",
    "atomics", "fphp",  "asimdhp", "cpuid", "asimdrdm", "jscvt",  "fcma", "lrcpc",
    "dcpop",   "sha3",  "sm3",     "sm4",   "asimddp",  "sha512", "sve",  "asimdfhm",
    "dit",     "uscat", "ilrcpc",  "flagm", "ssbs",     "sb",     "paca", "pacg",
};

constexpr std::array<std::string_view, 32> kHwcap2Str = {
    "dcpodp",    "sve2",      "sveaes",  "svepmull",  "svebitperm", "svesha3",  "svesm4",
    "flagm2",    "frint",     "svei8mm", "svef32mm",  "svef64mm",   "svebf16",  "i8mm",
    "bf16",      "dgh",       "rng",     "bti",       "mte",        "ecv",      "afp",
    "rpres",     "mte3",      "sme",     "smei16i64", "smef64f64",  "smei8i32", "smef16f32",
    "smeb16f32", "smef32f32", "smefa64", "wfxt",
};

enum class SveVersion : int {
  kDefault = 0,
  kSve = 1,
  kSve2 = 2,
};

std::ostream& operator<<(std::ostream& os, SveVersion version) {
  switch (version) {
    case SveVersion::kDefault:
      return os << "default";
    case SveVersion::kSve:
      return os << "sve";
    case SveVersion::kSve2:
      return os << "sve2";
  }
  return os << "unknown(" << static_cast<int>(version) << ")";
}

__attribute__((target_version("default"))) uint64_t SveVectorBytesOrZero() { return 0; }

__attribute__((target_version("sve"))) uint64_t SveVectorBytesOrZero() {
  uint64_t vl_bytes = 0;
  __asm__("cntb %0" : "=r"(vl_bytes));
  return vl_bytes;
}

__attribute__((target_version("default"))) SveVersion SelectSveOrDefault() {
  return SveVersion::kDefault;
}

__attribute__((target_version("sve"))) SveVersion SelectSveOrDefault() { return SveVersion::kSve; }

__attribute__((target_version("default"))) SveVersion SelectSve2OrDefault() {
  return SveVersion::kDefault;
}

__attribute__((target_version("sve2"))) SveVersion SelectSve2OrDefault() {
  __asm__ volatile("ptrue p0.s\n\thistcnt z0.s, p0/z, z0.s, z0.s" : : : "z0", "p0");
  return SveVersion::kSve2;
}

__attribute__((target_version("default"))) SveVersion SelectBestSveVersion() {
  return SveVersion::kDefault;
}

__attribute__((target_version("sve"))) SveVersion SelectBestSveVersion() {
  uint64_t vl_bytes = 0;
  __asm__ volatile("cntb %0" : "=r"(vl_bytes));
  (void)vl_bytes;
  return SveVersion::kSve;
}

__attribute__((target_version("sve2"))) SveVersion SelectBestSveVersion() {
  __asm__ volatile("ptrue p0.s\n\thistcnt z0.s, p0/z, z0.s, z0.s" : : : "z0", "p0");
  return SveVersion::kSve2;
}
#endif  // defined(__aarch64__)

class CpuinfoTest : public ::testing::Test {};

TEST_F(CpuinfoTest, Cpuinfo) {
  std::fstream cpuinfo("/proc/cpuinfo");
  ASSERT_TRUE(cpuinfo.is_open());

  std::optional<std::string> features_line;
  std::string line;
  while (std::getline(cpuinfo, line)) {
    if (!features_line && line.starts_with("Features\t:")) {
      features_line = line;
    }
  }
  EXPECT_TRUE(cpuinfo.eof());

#if defined(__aarch64__)
  std::stringstream ss;
  ss << "Features\t:";
  for (size_t i = 0; i < kHwcapStr.size(); i++) {
    if (getauxval(AT_HWCAP) & (1UL << i)) {
      ss << " " << kHwcapStr[i];
    }
  }
  for (size_t i = 0; i < kHwcap2Str.size(); i++) {
    if (getauxval(AT_HWCAP2) & (1UL << i)) {
      ss << " " << kHwcap2Str[i];
    }
  }
  const auto expected_features_line = ss.str();

  ASSERT_TRUE(features_line.has_value());
  EXPECT_EQ(*features_line, expected_features_line);
#endif
}

#if defined(__aarch64__)
TEST_F(CpuinfoTest, SveFunctionMultiVersioning) {
  const unsigned long hwcap = getauxval(AT_HWCAP);
  const unsigned long hwcap2 = getauxval(AT_HWCAP2);
  const bool has_sve = (hwcap & kHwcapSve) != 0;
  const bool has_sve2 = (hwcap2 & kHwcap2Sve2) != 0;

  if (has_sve2) {
    EXPECT_TRUE(has_sve) << "HWCAP2_SVE2 must not be reported without HWCAP_SVE";
  }
  if (has_sve) {
    // Per ACLE Function Multi-Versioning (FMV) dependency rules (used by LLVM/compiler-rt), "sve"
    // and "sve2" targets transitively require FEAT_FP (HWCAP_FP) and FEAT_FP16 (HWCAP_FPHP).
    EXPECT_NE(hwcap & kHwcapFp, 0UL);
    EXPECT_NE(hwcap & kHwcapAsimd, 0UL);
    EXPECT_NE(hwcap & kHwcapFphp, 0UL);
    EXPECT_NE(hwcap & kHwcapAsimdhp, 0UL);
  }

  EXPECT_EQ(static_cast<bool>(__builtin_cpu_supports("sve")), has_sve);
  EXPECT_EQ(static_cast<bool>(__builtin_cpu_supports("sve2")), has_sve2);

  if (has_sve) {
    EXPECT_EQ(SelectSveOrDefault(), SveVersion::kSve);
    const uint64_t vl_bytes = SveVectorBytesOrZero();
    EXPECT_GE(vl_bytes, 16u);
    EXPECT_LE(vl_bytes, 256u);
    EXPECT_EQ(vl_bytes % 16, 0u);
  } else {
    EXPECT_EQ(SelectSveOrDefault(), SveVersion::kDefault);
    EXPECT_EQ(SveVectorBytesOrZero(), 0u);
  }

  if (has_sve2) {
    EXPECT_EQ(SelectSve2OrDefault(), SveVersion::kSve2);
    EXPECT_EQ(SelectBestSveVersion(), SveVersion::kSve2);
  } else if (has_sve) {
    EXPECT_EQ(SelectSve2OrDefault(), SveVersion::kDefault);
    EXPECT_EQ(SelectBestSveVersion(), SveVersion::kSve);
  } else {
    EXPECT_EQ(SelectSve2OrDefault(), SveVersion::kDefault);
    EXPECT_EQ(SelectBestSveVersion(), SveVersion::kDefault);
  }
}
#endif  // defined(__aarch64__)

}  // namespace
