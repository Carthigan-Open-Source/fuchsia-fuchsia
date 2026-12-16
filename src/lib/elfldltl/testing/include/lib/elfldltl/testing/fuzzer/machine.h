// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_MACHINE_H_
#define SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_MACHINE_H_

#include <lib/elfldltl/constants.h>
#include <lib/elfldltl/machine.h>

#include <array>
#include <cstdint>

#include <fuzzer/FuzzedDataProvider.h>

namespace elfldltl::testing {

// This is instantiated via elfldltl::AllSupportedMachines to get the list.
template <ElfMachine... Machines>
struct FuzzerMachineList {
  static constexpr std::array kMachines{Machines...};
};

// This usually returns one of the machines elfldltl supports, but now and
// then an arbitrary e_machine value instead, so that code handling ELF files
// for any architecture sees both.
inline ElfMachine ConsumeElfMachine(FuzzedDataProvider& provider) {
  constexpr const auto& kMachines = AllSupportedMachines<FuzzerMachineList>::kMachines;
  if (provider.ConsumeIntegralInRange<uint8_t>(0, 15) == 15) {
    return static_cast<ElfMachine>(provider.ConsumeIntegral<uint16_t>());
  }
  return provider.PickValueInArray(kMachines);
}

}  // namespace elfldltl::testing

#endif  // SRC_LIB_ELFLDLTL_TESTING_INCLUDE_LIB_ELFLDLTL_TESTING_FUZZER_MACHINE_H_
