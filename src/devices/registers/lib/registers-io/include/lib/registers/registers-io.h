// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_REGISTERS_LIB_REGISTERS_IO_INCLUDE_LIB_REGISTERS_REGISTERS_IO_H_
#define SRC_DEVICES_REGISTERS_LIB_REGISTERS_IO_INCLUDE_LIB_REGISTERS_REGISTERS_IO_H_

#include <fidl/fuchsia.hardware.registers/cpp/wire.h>
#include <lib/zx/result.h>
#include <zircon/assert.h>
#include <zircon/types.h>

#include <cstdint>
#include <optional>
#include <utility>
#include <vector>

namespace registers {

// The registers a driver was granted through fuchsia.hardware.registers.
//
// Each register access (as well as GetMasks in Create) performs a synchronous FIDL call, so
// instances are intended for slow-path initialization and configuration on a dispatcher that allows
// synchronous calls and must not be used in interrupt or data paths.
//
// Instances cache the client's granted register masks at creation via GetMasks and pass the
// register's granted mask on each read and write, rejecting writes that set bits outside the grant.
//
// ReadRegister and WriteRegister hold no per-call state, so threads can call them concurrently.
// Callers performing read-modify-write sequences on the same register must synchronize externally.
class Registers {
 public:
  static zx::result<Registers> Create(
      fidl::ClientEnd<fuchsia_hardware_registers::Device> client_end);

  Registers(Registers&&) noexcept = default;
  Registers& operator=(Registers&&) noexcept = default;
  Registers(const Registers&) = delete;
  Registers& operator=(const Registers&) = delete;

  // Reads the granted bits of the register at offset.
  template <typename IntType>
  zx::result<IntType> ReadRegister(uint32_t offset) const;

  // Writes the granted bits of the register at offset. value must not set bits outside the
  // grant.
  template <typename IntType>
  zx::result<> WriteRegister(IntType value, uint32_t offset) const;

 private:
  struct GrantRange {
    uint64_t base = 0;
    uint64_t count = 0;
    uint8_t width = 0;
    uint64_t mask = 0;
  };

  Registers(fidl::WireSyncClient<fuchsia_hardware_registers::Device> client,
            std::vector<GrantRange> grants)
      : client_(std::move(client)), grants_(std::move(grants)) {}

  std::optional<uint64_t> LookupGrant(uint32_t offset, uint8_t expected_width) const;

  fidl::WireSyncClient<fuchsia_hardware_registers::Device> client_;
  std::vector<GrantRange> grants_;
};

// hwreg I/O backend for one sequence of accesses to a Registers.
//
// hwreg's ReadFrom and WriteTo can't return a status, so the first failed read or write is latched
// and later operations are dropped. Callers check status() after the sequence:
//
//   registers::RegistersIo io(registers);
//   Reg::Get().ReadFrom(&io).set_field(1).WriteTo(&io);
//   if (zx::result status = io.status(); status.is_error()) { ... }
//
// The latch belongs to the instance, so each caller creates its own on the stack. Instances are
// not thread-safe and must not outlive their Registers.
class RegistersIo {
 public:
  explicit RegistersIo(const Registers& registers) : registers_(registers) {}
  RegistersIo(const Registers&&) = delete;

  ~RegistersIo() {
    ZX_DEBUG_ASSERT_MSG(!unchecked_, "RegistersIo destroyed without checking status()");
  }

  RegistersIo(const RegistersIo&) = delete;
  RegistersIo& operator=(const RegistersIo&) = delete;
  RegistersIo(RegistersIo&&) = delete;
  RegistersIo& operator=(RegistersIo&&) = delete;

  template <typename IntType>
  IntType Read(uint32_t offset) {
    unchecked_ = true;
    if (status_.is_error()) {
      return 0;
    }
    zx::result<IntType> result = registers_.ReadRegister<IntType>(offset);
    if (result.is_error()) {
      status_ = result.take_error();
      return 0;
    }
    return *result;
  }

  template <typename IntType>
  void Write(IntType value, uint32_t offset) {
    unchecked_ = true;
    if (status_.is_error()) {
      return;
    }
    status_ = registers_.WriteRegister(value, offset);
  }

  // Returns the error from the first failed read or write, which stays latched for the life of the
  // instance. Every read or write must be followed by a call to status() before destruction.
  [[nodiscard]] zx::result<> status() {
    unchecked_ = false;
    return status_;
  }

 private:
  const Registers& registers_;
  zx::result<> status_ = zx::ok();
  bool unchecked_ = false;
};

}  // namespace registers

#endif  // SRC_DEVICES_REGISTERS_LIB_REGISTERS_IO_INCLUDE_LIB_REGISTERS_REGISTERS_IO_H_
