// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/lib/unwinder/cfi_unwinder.h"

#include <cstdint>
#include <memory>
#include <utility>

#include "src/lib/unwinder/cfi_module.h"
#include "src/lib/unwinder/elf_module_cache.h"
#include "src/lib/unwinder/error.h"
#include "src/lib/unwinder/loaded_elf_module.h"
#include "src/lib/unwinder/registers.h"

namespace unwinder {

CfiUnwinder::CfiUnwinder(const ElfModuleCache& elf_module_cache) : UnwinderBase(elf_module_cache) {}

CfiUnwinder::~CfiUnwinder() = default;

Error CfiUnwinder::Step(Memory* stack, const Frame& current, Frame& next) {
  if (auto result = Step(stack, current.regs, next.regs, current.pc_is_return_address);
      result.is_error()) {
    return result.error_value();
  } else {
    next.is_signal_frame = result.value();
  }

  return Success();
}

fit::result<Error, bool> CfiUnwinder::Step(Memory* stack, const Registers& current, Registers& next,
                                           bool is_return_address) {
  uint64_t pc;
  if (auto err = current.GetPC(pc); err.has_err()) {
    return fit::error(err);
  }

  Registers regs = current;

  // is_return_address indicates whether pc in the current registers is a return address from a
  // previous "Step". If it is, we need to subtract 1 to find the call site because "call" could
  // be the last instruction of a nonreturn function and now the PC is pointing outside of the
  // valid code boundary.
  //
  // Subtracting 1 is sufficient here because in CfiParser::ParseInstructions, we scan CFI until
  // pc > pc_limit. So it's still correct even if pc_limit is not pointing to the beginning of an
  // instruction.
  if (is_return_address) {
    pc -= 1;
    regs.SetPC(pc);
  }

  auto cfi_module = GetCfiModuleInfoForPc(pc);
  if (cfi_module.is_error()) {
    return cfi_module.take_error();
  }

  auto result = cfi_module->get().Step(stack, regs, next);
  if (result.is_error()) {
    return result;
  }

  return fit::ok(result.value());
}

void CfiUnwinder::AsyncStep(AsyncMemory* stack, const Frame& current,
                            fit::callback<void(Error, Registers)> cb) {
  AsyncStep(stack, current.regs, current.pc_is_return_address, std::move(cb));
}

void CfiUnwinder::AsyncStep(AsyncMemory* stack, const Registers& current, bool is_return_address,
                            fit::callback<void(Error, Registers)> cb) {
  uint64_t pc;
  if (auto err = current.GetPC(pc); err.has_err()) {
    return cb(err, Registers(current.arch()));
  }

  Registers regs = current;

  // is_return_address indicates whether pc in the current registers is a return address from a
  // previous "Step". If it is, we need to subtract 1 to find the call site because "call" could
  // be the last instruction of a nonreturn function and now the PC is pointing outside of the
  // valid code boundary.
  //
  // Subtracting 1 is sufficient here because in CfiParser::ParseInstructions, we scan CFI until
  // pc > pc_limit. So it's still correct even if pc_limit is not pointing to the beginning of an
  // instruction.
  if (is_return_address) {
    pc -= 1;
    regs.SetPC(pc);
  }

  auto cfi_module = GetCfiModuleInfoForPc(pc);
  if (cfi_module.is_error()) {
    return cb(cfi_module.error_value(), Registers(current.arch()));
  }

  return cfi_module->get().AsyncStep(stack, regs,
                                     [cb = std::move(cb)](Error err, Registers next_regs) mutable {
                                       cb(err, std::move(next_regs));
                                     });
}

fit::result<Error, CfiUnwinder::CfiModuleRef> CfiUnwinder::GetCfiModuleInfoForPc(uint64_t pc) {
  auto loaded_elf_module_res = module_cache().GetLoadedElfModuleForPc(pc);
  if (loaded_elf_module_res.is_error()) {
    return loaded_elf_module_res.take_error();
  }

  const LoadedElfModule& loaded_elf_module = loaded_elf_module_res->get();
  auto found = module_map_.find(loaded_elf_module.load_address());

  if (found == module_map_.end()) {
    // Not in our cache yet, create a new one from the ELF module.
    auto cfi_module = CfiModule::FromLoadedElfModule(loaded_elf_module);
    if (cfi_module.is_error()) {
      return cfi_module.take_error();
    }

    auto inserted = module_map_.emplace(loaded_elf_module.load_address(), std::move(*cfi_module));
    return fit::ok(CfiModuleRef(*inserted.first->second));
  }

  // Already loaded.
  return fit::ok(CfiUnwinder::CfiModuleRef(*found->second));
}

}  // namespace unwinder
