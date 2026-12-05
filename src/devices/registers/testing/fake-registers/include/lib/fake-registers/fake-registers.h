// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_REGISTERS_TESTING_FAKE_REGISTERS_INCLUDE_LIB_FAKE_REGISTERS_FAKE_REGISTERS_H_
#define SRC_DEVICES_REGISTERS_TESTING_FAKE_REGISTERS_INCLUDE_LIB_FAKE_REGISTERS_FAKE_REGISTERS_H_

#include <fidl/fuchsia.hardware.registers/cpp/wire.h>
#include <lib/async/dispatcher.h>
#include <lib/zx/result.h>
#include <zircon/assert.h>
#include <zircon/types.h>

#include <cstdint>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <type_traits>
#include <unordered_map>
#include <utility>
#include <vector>

namespace fake_registers {

// Stateful fake implementation of fuchsia.hardware.registers.Device for unit tests.
//
// Maintains a backing register value table and granted mask table, enforcing VerifyMask on reads
// and writes and applying masked RMW (ModifyBits) on writes just like the production registers
// driver.
//
// Active server bindings share ownership of the internal WireServer state via std::shared_ptr,
// so FakeRegisters may be destroyed before dispatcher_ shuts down.
class FakeRegisters {
 public:
  struct ReadRecord {
    uint64_t offset = 0;
    uint64_t mask = 0;
    uint8_t width = 0;
  };

  struct WriteRecord {
    uint64_t offset = 0;
    uint64_t mask = 0;
    uint64_t value = 0;
    uint8_t width = 0;
  };

  explicit FakeRegisters(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}
  ~FakeRegisters() = default;

  // Configures a granted mask returned by GetMasks() and enforced on reads and writes.
  template <typename T>
  void SetMask(uint64_t offset, T mask, uint32_t count = 1) {
    server_->SetMask(offset, mask, count);
  }

  template <typename T>
  void SetRegister(uint64_t offset, T value) {
    server_->SetRegister(offset, value);
  }

  // Marks bits in ro_mask at offset as hardware read-only so writes preserve their seeded
  // state while still validating the caller's write mask against SetMask().
  template <typename T>
  void SetReadOnlyMask(uint64_t offset, T ro_mask) {
    server_->SetReadOnlyMask(offset, ro_mask);
  }

  template <typename T>
  T GetRegister(uint64_t offset) const {
    return server_->GetRegister<T>(offset);
  }

  void InjectNextReadError(zx_status_t status) { server_->InjectNextReadError(status); }
  void InjectNextWriteError(zx_status_t status) { server_->InjectNextWriteError(status); }
  void InjectGetMasksError(zx_status_t status) { server_->InjectGetMasksError(status); }

  std::vector<ReadRecord> reads() const { return server_->reads(); }
  std::vector<WriteRecord> writes() const { return server_->writes(); }

  // Uses fidl::BindServer rather than fidl::ServerBindingGroup so tests can construct FakeRegisters
  // and call Connect() on the main test thread while running dispatcher_ on a background
  // async::Loop thread without tripping ServerBindingGroup's single-thread SynchronizationChecker.
  zx::result<fidl::ClientEnd<fuchsia_hardware_registers::Device>> Connect() {
    auto [client, server] = fidl::Endpoints<fuchsia_hardware_registers::Device>::Create();
    fidl::BindServer(dispatcher_, std::move(server), server_);
    return zx::ok(std::move(client));
  }

  fuchsia_hardware_registers::Service::InstanceHandler GetInstanceHandler() {
    return fuchsia_hardware_registers::Service::InstanceHandler({
        .device =
            [dispatcher = dispatcher_,
             server = server_](fidl::ServerEnd<fuchsia_hardware_registers::Device> server_end) {
              fidl::BindServer(dispatcher, std::move(server_end), server);
            },
    });
  }

 private:
  class Server final : public fidl::WireServer<fuchsia_hardware_registers::Device> {
   public:
    Server() = default;

    template <typename T>
    void SetMask(uint64_t offset, T mask, uint32_t count = 1) {
      static_assert(std::is_same_v<T, uint8_t> || std::is_same_v<T, uint16_t> ||
                    std::is_same_v<T, uint32_t> || std::is_same_v<T, uint64_t>);
      std::scoped_lock lock(lock_);
      masks_[offset] = MaskConfig{
          .width = sizeof(T),
          .mask = static_cast<uint64_t>(mask),
          .count = count,
      };
    }

    template <typename T>
    void SetRegister(uint64_t offset, T value) {
      static_assert(std::is_same_v<T, uint8_t> || std::is_same_v<T, uint16_t> ||
                    std::is_same_v<T, uint32_t> || std::is_same_v<T, uint64_t>);
      std::scoped_lock lock(lock_);
      registers_[offset] = static_cast<uint64_t>(value);
    }

    template <typename T>
    void SetReadOnlyMask(uint64_t offset, T ro_mask) {
      static_assert(std::is_same_v<T, uint8_t> || std::is_same_v<T, uint16_t> ||
                    std::is_same_v<T, uint32_t> || std::is_same_v<T, uint64_t>);
      std::scoped_lock lock(lock_);
      read_only_masks_[offset] = static_cast<uint64_t>(ro_mask);
    }

    template <typename T>
    T GetRegister(uint64_t offset) const {
      static_assert(std::is_same_v<T, uint8_t> || std::is_same_v<T, uint16_t> ||
                    std::is_same_v<T, uint32_t> || std::is_same_v<T, uint64_t>);
      std::scoped_lock lock(lock_);
      return GetRegisterLocked<T>(offset);
    }

    void InjectNextReadError(zx_status_t status) {
      std::scoped_lock lock(lock_);
      next_read_error_ = status;
    }
    void InjectNextWriteError(zx_status_t status) {
      std::scoped_lock lock(lock_);
      next_write_error_ = status;
    }
    void InjectGetMasksError(zx_status_t status) {
      std::scoped_lock lock(lock_);
      get_masks_error_ = status;
    }

    std::vector<ReadRecord> reads() const {
      std::scoped_lock lock(lock_);
      return reads_;
    }
    std::vector<WriteRecord> writes() const {
      std::scoped_lock lock(lock_);
      return writes_;
    }

    // fidl::WireServer<fuchsia_hardware_registers::Device> implementation.
    void ReadRegister8(ReadRegister8RequestView request,
                       ReadRegister8Completer::Sync& completer) override {
      HandleRead<uint8_t>(request->offset, request->mask, completer);
    }
    void ReadRegister16(ReadRegister16RequestView request,
                        ReadRegister16Completer::Sync& completer) override {
      HandleRead<uint16_t>(request->offset, request->mask, completer);
    }
    void ReadRegister32(ReadRegister32RequestView request,
                        ReadRegister32Completer::Sync& completer) override {
      HandleRead<uint32_t>(request->offset, request->mask, completer);
    }
    void ReadRegister64(ReadRegister64RequestView request,
                        ReadRegister64Completer::Sync& completer) override {
      HandleRead<uint64_t>(request->offset, request->mask, completer);
    }

    void WriteRegister8(WriteRegister8RequestView request,
                        WriteRegister8Completer::Sync& completer) override {
      HandleWrite<uint8_t>(request->offset, request->mask, request->value, completer);
    }
    void WriteRegister16(WriteRegister16RequestView request,
                         WriteRegister16Completer::Sync& completer) override {
      HandleWrite<uint16_t>(request->offset, request->mask, request->value, completer);
    }
    void WriteRegister32(WriteRegister32RequestView request,
                         WriteRegister32Completer::Sync& completer) override {
      HandleWrite<uint32_t>(request->offset, request->mask, request->value, completer);
    }
    void WriteRegister64(WriteRegister64RequestView request,
                         WriteRegister64Completer::Sync& completer) override {
      HandleWrite<uint64_t>(request->offset, request->mask, request->value, completer);
    }

    void GetMasks(GetMasksCompleter::Sync& completer) override {
      std::scoped_lock lock(lock_);
      if (std::optional<zx_status_t> err = std::exchange(get_masks_error_, std::nullopt);
          err.has_value()) {
        completer.ReplyError(*err);
        return;
      }

      fidl::Arena arena;
      fidl::VectorView<fuchsia_hardware_registers::wire::RegisterMask> masks(arena, masks_.size());
      size_t i = 0;
      for (const auto& [offset, cfg] : masks_) {
        fuchsia_hardware_registers::wire::Mask wire_mask;
        switch (cfg.width) {
          case 1:
            wire_mask =
                fuchsia_hardware_registers::wire::Mask::WithR8(static_cast<uint8_t>(cfg.mask));
            break;
          case 2:
            wire_mask =
                fuchsia_hardware_registers::wire::Mask::WithR16(static_cast<uint16_t>(cfg.mask));
            break;
          case 4:
            wire_mask =
                fuchsia_hardware_registers::wire::Mask::WithR32(static_cast<uint32_t>(cfg.mask));
            break;
          case 8:
            wire_mask = fuchsia_hardware_registers::wire::Mask::WithR64(arena, cfg.mask);
            break;
          default:
            ZX_PANIC("Invalid register width: %u", cfg.width);
        }
        masks[i++] = fuchsia_hardware_registers::wire::RegisterMask::Builder(arena)
                         .offset(offset)
                         .mask(wire_mask)
                         .count(cfg.count)
                         .Build();
      }
      completer.ReplySuccess(masks);
    }

   private:
    struct MaskConfig {
      uint8_t width = 0;
      uint64_t mask = 0;
      uint32_t count = 1;
    };

    template <typename T>
    T GetRegisterLocked(uint64_t offset) const {
      auto it = registers_.find(offset);
      return it == registers_.end() ? 0 : static_cast<T>(it->second);
    }

    template <typename T>
    bool VerifyMaskLocked(T mask, uint64_t offset) const {
      if (offset % sizeof(T) != 0) {
        return false;
      }
      auto it = masks_.upper_bound(offset);
      if (it == masks_.begin()) {
        return false;
      }
      --it;
      const auto& [base_offset, cfg] = *it;
      if (cfg.width != sizeof(T) || cfg.count == 0) {
        return false;
      }
      if ((offset - base_offset) / sizeof(T) >= cfg.count) {
        return false;
      }
      const T allowed = static_cast<T>(cfg.mask);
      return (mask | allowed) == allowed;
    }

    template <typename T, typename Completer>
    void HandleRead(uint64_t offset, T mask, Completer& completer) {
      std::scoped_lock lock(lock_);
      reads_.push_back(ReadRecord{
          .offset = offset,
          .mask = static_cast<uint64_t>(mask),
          .width = sizeof(T),
      });

      if (std::optional<zx_status_t> err = std::exchange(next_read_error_, std::nullopt);
          err.has_value()) {
        completer.ReplyError(*err);
        return;
      }

      if (!VerifyMaskLocked(mask, offset)) {
        completer.ReplyError(ZX_ERR_INVALID_ARGS);
        return;
      }

      const T val = static_cast<T>(static_cast<uint64_t>(GetRegisterLocked<T>(offset)) &
                                   static_cast<uint64_t>(mask));
      completer.ReplySuccess(val);
    }

    template <typename T, typename Completer>
    void HandleWrite(uint64_t offset, T mask, T value, Completer& completer) {
      std::scoped_lock lock(lock_);
      writes_.push_back(WriteRecord{
          .offset = offset,
          .mask = static_cast<uint64_t>(mask),
          .value = static_cast<uint64_t>(value),
          .width = sizeof(T),
      });

      if (std::optional<zx_status_t> err = std::exchange(next_write_error_, std::nullopt);
          err.has_value()) {
        completer.ReplyError(*err);
        return;
      }

      if (!VerifyMaskLocked(mask, offset)) {
        completer.ReplyError(ZX_ERR_INVALID_ARGS);
        return;
      }

      const uint64_t prev = GetRegisterLocked<T>(offset);
      const uint64_t mask_u64 = static_cast<uint64_t>(mask);
      const uint64_t val_u64 = static_cast<uint64_t>(value);
      uint64_t ro_mask = 0;
      if (auto it = read_only_masks_.find(offset); it != read_only_masks_.end()) {
        ro_mask = it->second;
      }
      const uint64_t writable_mask = mask_u64 & ~ro_mask;
      const T updated = static_cast<T>((prev & ~writable_mask) | (val_u64 & writable_mask));
      registers_[offset] = static_cast<uint64_t>(updated);
      completer.ReplySuccess();
    }

    mutable std::mutex lock_;
    std::map<uint64_t, MaskConfig> masks_;
    std::unordered_map<uint64_t, uint64_t> read_only_masks_;
    std::unordered_map<uint64_t, uint64_t> registers_;
    std::vector<ReadRecord> reads_;
    std::vector<WriteRecord> writes_;
    std::optional<zx_status_t> next_read_error_;
    std::optional<zx_status_t> next_write_error_;
    std::optional<zx_status_t> get_masks_error_;
  };

  async_dispatcher_t* dispatcher_;
  std::shared_ptr<Server> server_ = std::make_shared<Server>();
};

}  // namespace fake_registers

#endif  // SRC_DEVICES_REGISTERS_TESTING_FAKE_REGISTERS_INCLUDE_LIB_FAKE_REGISTERS_FAKE_REGISTERS_H_
