// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "dw-i2c.h"

#include <lib/driver/component/cpp/driver_export.h>
#include <lib/driver/component/cpp/node_offers.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/sync/completion.h>
#include <lib/zx/clock.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <zircon/assert.h>
#include <zircon/syscalls/port.h>

#include <algorithm>
#include <array>
#include <memory>
#include <mutex>

namespace dw_i2c {

namespace {

using fuchsia_driver_framework::HealthCheckError;
using fuchsia_driver_framework::HealthCheckRequest;
using fuchsia_driver_framework::HealthCheckResponse;
using fuchsia_driver_framework::HealthCondition;
using fuchsia_driver_framework::HealthDiagnosticItem;
using fuchsia_driver_framework::HealthDiagnosticValue;
using fuchsia_driver_framework::HealthStatus;

// Converts the result of a two-way FIDL call with an error syntax to a zx::result, logging any
// failure at error.
template <typename ResultType>
zx::result<> CheckFidlResult(const ResultType& result, std::string_view action) {
  if (!result.ok()) {
    fdf::error("Failed to send request to {}: {}", action, result.status_string());
    return zx::error(result.status());
  }
  if (result->is_error()) {
    fdf::error("Failed to {}: {}", action, zx_status_get_string(result->error_value()));
    return zx::error(result->error_value());
  }
  return zx::ok();
}

}  // namespace

bool DwI2c::HasLatchedCondition(std::string_view reason_code) const {
  return std::ranges::any_of(health_latch_.Snapshot(), [reason_code](const HealthCondition& cond) {
    return cond.reason_code() == reason_code;
  });
}

void DwI2c::RecordTimeout(std::string_view reason) {
  ++timeout_count_;
  HealthCondition cond;
  cond.reason_code(std::string(reason));
  cond.status(HealthStatus::kDegraded);
  cond.message("I2C transaction or controller wait timed out");
  cond.diagnostics(
      {{HealthDiagnosticItem({.key = std::string(kDiagTimeoutCount),
                              .value = HealthDiagnosticValue::WithUintValue(timeout_count_)})}});
  health_latch_.Raise(std::move(cond));
}

void DwI2c::RaiseSclStuckLow(uint32_t raw_intr_stat) {
  HealthCondition cond;
  cond.reason_code(std::string(kReasonSclStuckLow));
  cond.status(HealthStatus::kDegraded);
  cond.message("I2C SCL line stuck low");
  cond.diagnostics(
      {{HealthDiagnosticItem({.key = std::string(kDiagRawIntrStat),
                              .value = HealthDiagnosticValue::WithUintValue(raw_intr_stat)})}});
  health_latch_.Raise(std::move(cond));
}

void DwI2c::RecordPowerUpFailure(std::string_view reason) {
  ++power_up_failures_;
  HealthCondition cond;
  cond.reason_code(std::string(kReasonResumeFailed));
  cond.status(HealthStatus::kUnhealthy);
  cond.message("Powering up the I2C controller failed");
  cond.diagnostics({{HealthDiagnosticItem(
      {.key = std::string(kDiagReason),
       .value = HealthDiagnosticValue::WithStringValue(std::string(reason))})}});
  health_latch_.Raise(std::move(cond));
}

void DwI2c::RecordPowerReleaseFailure(std::string_view reason) {
  ++power_down_failures_;
  HealthCondition cond;
  cond.reason_code(std::string(kReasonPowerReleaseFailed));
  cond.status(HealthStatus::kUnhealthy);
  cond.message("Failed to release I2C controller power resource");
  cond.diagnostics({{HealthDiagnosticItem(
      {.key = std::string(kDiagReason),
       .value = HealthDiagnosticValue::WithStringValue(std::string(reason))})}});
  health_latch_.Raise(std::move(cond));
}

void DwI2c::Dumpstate() {
  fdf::info("DW_kI2cEnable_STATUS = \t0x{:x}",
            EnableStatusReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_kI2cEnable = \t0x{:x}", EnableReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_CON = \t0x{:x}", ControlReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_TAR = \t0x{:x}", TargetAddressReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_HS_MADDR = \t0x{:x}",
            HSMasterAddrReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_SS_SCL_HCNT = \t0x{:x}",
            StandardSpeedSclHighCountReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_SS_SCL_LCNT = \t0x{:x}",
            StandardSpeedSclLowCountReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_FS_SCL_HCNT = \t0x{:x}",
            FastSpeedSclHighCountReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_FS_SCL_LCNT = \t0x{:x}",
            FastSpeedSclLowCountReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_INTR_MASK = \t0x{:x}",
            InterruptMaskReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_RAW_INTR_STAT = \t0x{:x}",
            RawInterruptStatusReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_RX_TL = \t0x{:x}",
            RxFifoThresholdReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_TX_TL = \t0x{:x}",
            TxFifoThresholdReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_STATUS = \t0x{:x}", StatusReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_TXFLR = \t0x{:x}", TxFifoLevelReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_RXFLR = \t0x{:x}", RxFifoLevelReg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_COMP_PARAM_1 = \t0x{:x}",
            CompParam1Reg::Get().ReadFrom(&mmio_.value()).reg_value());
  fdf::info("DW_I2C_TX_ABRT_SOURCE = \t0x{:x}",
            TxAbrtSourceReg::Get().ReadFrom(&mmio_.value()).reg_value());
}

zx::result<> DwI2c::EnableAndWait(bool enable) {
  uint32_t poll = 0;

  // Set enable bit.
  auto enable_reg = EnableReg::Get().ReadFrom(&mmio_.value());
  enable_reg.set_enable(enable).WriteTo(&mmio_.value());

  do {
    if (EnableStatusReg::Get().ReadFrom(&mmio_.value()).enable() == enable) {
      // We are done. Exit.
      return zx::ok();
    }
    // Sleep 10 times the signaling period for the highest i2c transfer speed (400K) ~25uS.
    zx_nanosleep(zx_deadline_after(kPollSleep));
  } while (poll++ < kMaxPoll);

  fdf::error("{}: Could not {} I2C contoller! DW_kI2cEnable_STATUS = 0x{:x}", __FUNCTION__,
             enable ? "enable" : "disable",
             EnableStatusReg::Get().ReadFrom(&mmio_.value()).enable());
  Dumpstate();

  // A controller that will not disable is as much of a fault as one that will not enable: the next
  // transfer cannot reprogram IC_TAR until IC_ENABLE_STATUS reads back disabled.
  RecordTimeout(enable ? kReasonEnableTimeout : kReasonDisableTimeout);

  return zx::error(ZX_ERR_TIMED_OUT);
}

zx::result<> DwI2c::Enable() { return EnableAndWait(kI2cEnable); }

void DwI2c::ClearInterrupts() {
  // Reading this register will clear all the interrupts.
  ClearInterruptReg::Get().ReadFrom(&mmio_.value());
}

void DwI2c::DisableInterrupts() { InterruptMaskReg::Get().FromValue(0).WriteTo(&mmio_.value()); }

void DwI2c::EnableInterrupts(uint32_t flag) {
  InterruptMaskReg::Get().FromValue(flag).WriteTo(&mmio_.value());
}

zx::result<> DwI2c::Disable() { return EnableAndWait(kI2cDisable); }

InterruptStatusReg DwI2c::ReadAndClearIrq() {
  auto irq = InterruptStatusReg::Get().ReadFrom(&mmio_.value());

  if (irq.tx_abrt()) {
    // The device did not respond with an ACK to its address. This is expected for some devices, so
    // don't log an error message.
    uint32_t abort_source = TxAbrtSourceReg::Get().ReadFrom(&mmio_.value()).reg_value();
    ++tx_abort_count_;
    last_abort_source_ = abort_source;
    fdf::error("dw-i2c: error on bus - Abort source 0x{:x}", abort_source);
    // ABRT_SOURCE should be read before clearing TX_ABRT.
    ClearTxAbrtReg::Get().ReadFrom(&mmio_.value());
  }
  if (irq.start_det()) {
    ClearStartDetReg::Get().ReadFrom(&mmio_.value());
  }
  if (irq.activity()) {
    ClearActivityReg::Get().ReadFrom(&mmio_.value());
  }
  if (irq.stop_det()) {
    ClearStopDetReg::Get().ReadFrom(&mmio_.value());
  }
  return irq;
}

zx::result<> DwI2c::WaitBusBusy() {
  uint32_t timeout = 0;
  auto status = StatusReg::Get();
  while (status.ReadFrom(&mmio_.value()).activity()) {
    if (timeout > 100) {
      return zx::error(ZX_ERR_TIMED_OUT);
    }
    zx_nanosleep(zx_deadline_after(ZX_USEC(10)));
    timeout++;
  }
  return zx::ok();
}

void DwI2c::SetOpsHelper(std::vector<Op> ops) {
  ops_ = std::move(ops);
  rx_op_idx_ = 0;
  tx_op_idx_ = 0;
  rx_done_len_ = 0;
  tx_done_len_ = 0;
  send_restart_ = false;
  rx_pending_ = 0;
}

zx::result<std::vector<fuchsia_hardware_i2cimpl::wire::ReadData>> DwI2c::PrepareOps(
    TransactRequestView request, fdf::Arena& arena) {
  if (request->op.empty() || !request->op[request->op.size() - 1].stop) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  for (const auto& op : request->op) {
    if (op.type.is_read_size()) {
      if (op.type.read_size() == 0) {
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
      if (op.type.read_size() > kMaxTransfer) {
        return zx::error(ZX_ERR_OUT_OF_RANGE);
      }
    } else if (op.type.is_write_data()) {
      if (op.type.write_data().empty()) {
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
      if (op.type.write_data().size() > kMaxTransfer) {
        return zx::error(ZX_ERR_OUT_OF_RANGE);
      }
    } else {
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
  }

  for (size_t i = 1; i < request->op.size(); ++i) {
    if (request->op[i].address != request->op[0].address) {
      return zx::error(ZX_ERR_NOT_SUPPORTED);
    }
  }

  size_t read_count = 0;
  for (const auto& op : request->op) {
    if (op.type.is_read_size()) {
      read_count++;
    }
  }

  std::vector<Op> ops;
  ops.reserve(request->op.size());
  std::vector<fuchsia_hardware_i2cimpl::wire::ReadData> reads;
  reads.reserve(read_count);

  for (const auto& op : request->op) {
    if (op.type.is_read_size()) {
      fidl::VectorView<uint8_t> dst(arena, op.type.read_size());
      reads.push_back({dst});
      ops.push_back(ReadOp{
          .data = std::span<uint8_t>(dst.data(), dst.size()),
          .stop = op.stop,
      });
    } else {
      ops.push_back(WriteOp{
          .data =
              std::span<const uint8_t>(op.type.write_data().data(), op.type.write_data().size()),
          .stop = op.stop,
      });
    }
  }

  SetOpsHelper(std::move(ops));
  return zx::ok(std::move(reads));
}

void DwI2c::DrainIrqPort(bool& irq_needs_ack) {
  if (irq_needs_ack) {
    irq_.ack();
    irq_needs_ack = false;
  }
  zx_port_packet_t packet;
  while (irq_port_.wait(zx::time::infinite_past(), &packet) == ZX_OK) {
    irq_.ack();
  }
}

zx::result<InterruptStatusReg> DwI2c::WaitForInterrupt(zx::time deadline, bool& irq_needs_ack) {
  while (true) {
    // Read the masked status register so masked raw bits (such as TX_EMPTY after all TX commands
    // are queued) do not wake the loop.
    if (auto reg = InterruptStatusReg::Get().ReadFrom(&mmio_.value()); reg.reg_value() != 0) {
      return zx::ok(reg);
    }
    if (irq_needs_ack) {
      // Only acknowledge the level-triggered interrupt after confirming all unmasked status bits
      // are clear.
      irq_.ack();
      irq_needs_ack = false;
      if (auto reg = InterruptStatusReg::Get().ReadFrom(&mmio_.value()); reg.reg_value() != 0) {
        return zx::ok(reg);
      }
    }
    zx_port_packet_t packet;
    zx_status_t status = irq_port_.wait(deadline, &packet);
    if (status == ZX_OK) {
      irq_needs_ack = true;
      continue;
    }
    if (status == ZX_ERR_TIMED_OUT) {
      auto raw_intr = RawInterruptStatusReg::Get().ReadFrom(&mmio_.value());
      RecordTimeout(kReasonTransactionTimeout);
      if (raw_intr.scl_stuck_low()) {
        RaiseSclStuckLow(raw_intr.reg_value());
      }
      fdf::error("I2C interrupt timeout! Raw IRQ: 0x{:x}", raw_intr.reg_value());
    } else {
      fdf::error("I2C interrupt wait failed: {}", zx_status_get_string(status));
    }
    return zx::error(status);
  }
}

zx::result<bool> DwI2c::ExecuteTransact() {
  DisableInterrupts();
  if (auto result = Enable(); result.is_error()) {
    fdf::error("I2C device enable failed {}", result.status_value());
    return result.take_error();
  }

  bool done = false;
  bool irq_needs_ack = false;
  zx_status_t error_status = ZX_OK;

  ClearInterrupts();
  DrainIrqPort(irq_needs_ack);

  // Prime the TX FIFO before unmasking interrupts so TX_EMPTY does not fire before the initial
  // commands are queued.
  if (auto res = Transmit(); res.is_error()) {
    error_status = res.status_value();
    done = true;
  }

  const zx::time deadline = zx::deadline_after(transfer_timeout_);
  while (!done) {
    if (zx::result status = WaitForInterrupt(deadline, irq_needs_ack); status.is_error()) {
      error_status = status.error_value();
      break;
    }

    auto reg = ReadAndClearIrq();

    if (reg.tx_abrt()) {
      fdf::error("I2C transaction aborted");
      error_status = ZX_ERR_IO;
      done = true;
    }

    if (!done && (reg.rx_full() || (reg.stop_det() && rx_pending_ > 0))) {
      if (auto res = Receive(); res.is_error()) {
        error_status = res.status_value();
        done = true;
      }
    }

    if (!done && reg.tx_empty()) {
      if (auto res = Transmit(); res.is_error()) {
        error_status = res.status_value();
        done = true;
      }
    }

    if (!done && reg.stop_det()) {
      auto tx_level = TxFifoLevelReg::Get().ReadFrom(&mmio_.value()).tx_fifo_level();
      if (rx_pending_ == 0 && tx_level == 0) {
        if (tx_op_idx_ < ops_.size()) {
          if (auto res = Transmit(); res.is_error()) {
            error_status = res.status_value();
            done = true;
          }
        } else {
          done = true;
        }
      }
    }
  }

  // Mask and clear controller interrupts before acknowledging and draining the interrupt port.
  DisableInterrupts();
  ClearInterrupts();
  DrainIrqPort(irq_needs_ack);

  // Wait for any post-STOP bus activity (clock-sync / tBUF lag) to clear before disabling the
  // controller. Do not fail an already-completed transfer if the bus remains active.
  if (error_status == ZX_OK) {
    if (auto result = WaitBusBusy(); result.is_error()) {
      fdf::warn("I2C bus still busy before disable: {}", result.status_string());
    }
  }

  // A disable timeout latches I2C_DISABLE_TIMEOUT (via EnableAndWait) but does not fail a transfer
  // that already completed on the bus; the caller uses the returned flag to decide what to clear.
  bool controller_disabled = true;
  if (auto result = Disable(); result.is_error()) {
    fdf::error("I2C device disable failed {}", result.status_value());
    controller_disabled = false;
  }

  if (error_status != ZX_OK) {
    return zx::error(error_status);
  }
  return zx::ok(controller_disabled);
}

void DwI2c::Transact(TransactRequestView request, fdf::Arena& arena,
                     TransactCompleter::Sync& completer) {
  if (request->op.empty()) {
    completer.buffer(arena).ReplySuccess({});
    return;
  }

  zx::result reads = PrepareOps(request, arena);
  if (reads.is_error()) {
    completer.buffer(arena).ReplyError(reads.error_value());
    return;
  }

  // A power-up failure has already been logged.
  if (zx::result result = PowerUp(); result.is_error()) {
    completer.buffer(arena).ReplyError(result.status_value());
    return;
  }

  zx::result<bool> transfer = RunTransaction(request->op[0].address);

  // The IO is complete, however it completed: keep the controller powered for `autosuspend_delay_`
  // in case another transaction follows.
  ScheduleAutosuspend();

  if (transfer.is_error()) {
    completer.buffer(arena).ReplyError(transfer.error_value());
    return;
  }

  if (*transfer && !HasLatchedCondition(kReasonPowerReleaseFailed)) {
    // A completed transfer proves the controller is powered, clocked, enabled and able to finish
    // bus I/O, so every transfer and resume fault is resolved. ClearAll() emits a single recovery
    // alert instead of one per cleared condition.
    health_latch_.ClearAll();
  } else {
    // Keep any fault this transfer did not disprove: I2C_DISABLE_TIMEOUT when the controller
    // refused to disable afterwards, and I2C_POWER_RELEASE_FAILED (which is permanent because
    // leaked votes are never retried).
    if (*transfer) {
      health_latch_.Clear(kReasonDisableTimeout);
    }
    for (std::string_view code :
         {kReasonEnableTimeout, kReasonBusBusyTimeout, kReasonTransactionTimeout,
          kReasonUnclockedMmioRead, kReasonSclStuckLow, kReasonResumeFailed}) {
      health_latch_.Clear(code);
    }
  }

  if (reads->empty()) {
    completer.buffer(arena).ReplySuccess({});
  } else {
    completer.buffer(arena).ReplySuccess({arena, *reads});
  }
}

zx::result<bool> DwI2c::RunTransaction(uint16_t address) {
  if (auto result = WaitBusBusy(); result.is_error()) {
    RecordTimeout(kReasonBusBusyTimeout);
    fdf::error("I2C bus wait failed {}", result.status_value());
    return result.take_error();
  }

  if (auto result = SetSlaveAddress(address); result.is_error()) {
    fdf::error("I2C set address failed {}", result.status_value());
    return result.take_error();
  }

  return ExecuteTransact();
}

zx::result<> DwI2c::SetSlaveAddress(uint16_t addr) {
  if (addr & (~k7BitAddrMask)) {
    // support 7bit for now
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  addr &= k7BitAddrMask;
  auto reg = TargetAddressReg::Get().ReadFrom(&mmio_.value());
  reg.set_target_address(addr).set_master_10bitaddr(0);
  reg.WriteTo(&mmio_.value());
  return zx::ok();
}

zx::result<> DwI2c::Receive() {
  if (rx_pending_ == 0) {
    fdf::error("dw-i2c: Bytes received without being requested");
    return zx::error(ZX_ERR_IO_OVERRUN);
  }

  uint32_t avail_read = RxFifoLevelReg::Get().ReadFrom(&mmio_.value()).rx_fifo_level();

  while ((avail_read != 0) && (rx_op_idx_ < ops_.size())) {
    auto& op = ops_[rx_op_idx_];
    if (std::holds_alternative<WriteOp>(op)) {
      rx_op_idx_++;
      continue;
    }
    auto& read_op = std::get<ReadOp>(op);
    read_op.data[rx_done_len_] =
        static_cast<uint8_t>(DataCommandReg::Get().ReadFrom(&mmio_.value()).data());
    rx_done_len_++;
    rx_pending_--;
    if (rx_done_len_ == read_op.data.size()) {
      rx_op_idx_++;
      rx_done_len_ = 0;
    }
    avail_read--;
  }

  if (avail_read != 0) {
    fdf::error("dw-i2c: {} more bytes received than requested", avail_read);
    return zx::error(ZX_ERR_IO_OVERRUN);
  }

  return zx::ok();
}

zx::result<> DwI2c::Transmit() {
  uint32_t tx_limit;

  tx_limit = tx_fifo_depth_ - TxFifoLevelReg::Get().ReadFrom(&mmio_.value()).tx_fifo_level();

  // TODO(https://fxbug.dev/34403)
  // If IC_EMPTYFIFO_HOLD_MASTER_EN = 0, then STOP is sent on TX_EMPTY. All commands should be
  // queued up as soon as possible to avoid this. Possible race leading to failed
  // transaction, if the irq thread is deschedule in the midst for tx command queuing.
  // This is the mode used in as370 and currently this issue is not addressed.
  // See bug https://fxbug.dev/34403 for details.
  // If IC_EMPTYFIFO_HOLD_MASTER_EN = 1, then STOP and RESTART must be sent explicitly, which is
  // handled by this code.
  bool stop_sent = false;
  while ((tx_limit != 0) && (tx_op_idx_ < ops_.size())) {
    auto& op = ops_[tx_op_idx_];
    auto cmd = DataCommandReg::Get().FromValue(0);
    bool stop = false;
    size_t len = 0;
    if (std::holds_alternative<ReadOp>(op)) {
      auto& read_op = std::get<ReadOp>(op);
      len = read_op.data.size() - tx_done_len_;
      stop = read_op.stop;
    } else {
      auto& write_op = std::get<WriteOp>(op);
      len = write_op.data.size() - tx_done_len_;
      stop = write_op.stop;
    }

    if (len == 1 && stop) {
      cmd.set_stop(1);
    }
    if (send_restart_) {
      cmd.set_start(1);
      send_restart_ = false;
    }

    if (std::holds_alternative<ReadOp>(op)) {
      auto& read_op = std::get<ReadOp>(op);
      cmd.set_command(1);
      rx_pending_++;
      if (tx_done_len_ == 0) {
        RxFifoThresholdReg::Get()
            .FromValue(0)
            .set_rx_threshold_level(static_cast<uint32_t>(read_op.data.size() - 1))
            .WriteTo(&mmio_.value());
      }
    } else {
      auto& write_op = std::get<WriteOp>(op);
      cmd.set_data(write_op.data[tx_done_len_]);
    }
    cmd.WriteTo(&mmio_.value());

    tx_done_len_++;
    if (len == 1) {
      tx_op_idx_++;
      tx_done_len_ = 0;
      send_restart_ = !stop;
      if (stop) {
        stop_sent = true;
        break;
      }
    }
    tx_limit--;
  }

  if (tx_op_idx_ == ops_.size() || stop_sent) {
    // All commands for the current STOP-delimited segment are queued. Mask TX_EMPTY so the
    // controller completes this STOP before any subsequent op is queued.
    EnableInterrupts(kI2cInterruptReadMask);
  } else {
    EnableInterrupts(kI2cInterruptDefaultMask);
  }

  return zx::ok();
}

zx::result<> DwI2c::HostInit() {
  // Make sure we are truly running on a DesignWire IP.
  auto dw_comp_type = CompTypeReg::Get().ReadFrom(&mmio_.value()).reg_value();

  if (dw_comp_type != kDwCompTypeNum) {
    ++unclocked_read_count_;
    HealthCondition cond;
    cond.reason_code(std::string(kReasonUnclockedMmioRead));
    cond.status(HealthStatus::kUnhealthy);
    cond.message("Unclocked MMIO read detected (CompTypeReg != expected)");
    cond.diagnostics(
        {{HealthDiagnosticItem({.key = std::string(kDiagCompType),
                                .value = HealthDiagnosticValue::WithUintValue(dw_comp_type)}),
          HealthDiagnosticItem({.key = std::string(kDiagExpectedCompType),
                                .value = HealthDiagnosticValue::WithUintValue(kDwCompTypeNum)})}});
    health_latch_.Raise(std::move(cond));
    fdf::error("{}: Incompatible IP Block detected. Expected = 0x{:x}, Actual = 0x{:x}",
               __FUNCTION__, kDwCompTypeNum, dw_comp_type);
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  health_latch_.Clear(kReasonUnclockedMmioRead);

  // Read the various capabilities of the fragment.
  auto comp_reg = CompParam1Reg::Get().ReadFrom(&mmio_.value());
  tx_fifo_depth_ = comp_reg.tx_buffer_depth();
  rx_fifo_depth_ = comp_reg.rx_buffer_depth();

  // Minimum fifo depth would be max transfer limit.
  kMaxTransfer = tx_fifo_depth_ > rx_fifo_depth_ ? rx_fifo_depth_ : tx_fifo_depth_;

  /* I2C Block Initialization based on DW_apb_i2c_databook Section 7.3 */

  // Disable I2C Block.
  if (auto status = Disable(); status.is_error()) {
    return status;
  }

  // Configure the controller:
  auto ctrl_reg = ControlReg::Get().FromValue(0);

  // - enable bus clear / stuck-line timeout detection (ignored as R/O 0 if unsynthesized)
  ctrl_reg.set_bus_clear_feature_ctrl(1);

  // - slave disable
  ctrl_reg.set_slave_disable(1);

  // - enable restart mode
  ctrl_reg.set_restart_en(1);

  // - set 7-bit address modeset
  ctrl_reg.set_master_10bitaddr(k7BitAddr);
  ctrl_reg.set_slave_10bitaddr(k7BitAddr);

  // - set speed to fast, master enable
  ctrl_reg.set_max_speed_mode(kFastMode);

  // - set master enable
  ctrl_reg.set_master_mode(1);

  // Write final mask.
  ctrl_reg.WriteTo(&mmio_.value());

  // If the IP block synthesized IC_BUS_CLEAR_FEATURE (so bit 11 latched), program the SCL
  // stuck-low timeout shorter than kTransferTimeout so stuck-SCL hangs assert SCL_STUCK_AT_LOW
  // before WaitForInterrupt() times out.
  if (ControlReg::Get().ReadFrom(&mmio_.value()).bus_clear_feature_ctrl()) {
    SclStuckAtLowTimeoutReg::Get()
        .FromValue(0)
        .set_scl_stuck_low_timeout(kSclStuckLowTimeoutCycles)
        .WriteTo(&mmio_.value());
  }

  // Write SS/FS LCNT and HCNT.
  StandardSpeedSclHighCountReg::Get()
      .ReadFrom(&mmio_.value())
      .set_ss_scl_hcnt(kSclStandardSpeedHcnt)
      .WriteTo(&mmio_.value());
  StandardSpeedSclLowCountReg::Get()
      .ReadFrom(&mmio_.value())
      .set_ss_scl_lcnt(kSclStandardSpeedLcnt)
      .WriteTo(&mmio_.value());
  FastSpeedSclHighCountReg::Get()
      .ReadFrom(&mmio_.value())
      .set_fs_scl_hcnt(kSclFastSpeedHcnt)
      .WriteTo(&mmio_.value());
  FastSpeedSclLowCountReg::Get()
      .ReadFrom(&mmio_.value())
      .set_fs_scl_lcnt(kSclFastSpeedLcnt)
      .WriteTo(&mmio_.value());

  // Set SDA Hold time.
  // Enable SDA hold for RX as well.
  SdaHoldReg::Get()
      .FromValue(0)
      .set_sda_hold_time_tx(kSdaHoldValue)
      .set_sda_hold_time_rx(kSdaHoldValue)
      .WriteTo(&mmio_.value());

  // Setup TX and RX FIFO Thresholds.
  TxFifoThresholdReg::Get()
      .ReadFrom(&mmio_.value())
      .set_tx_threshold_level(tx_fifo_depth_ / 2)
      .WriteTo(&mmio_.value());
  RxFifoThresholdReg::Get()
      .ReadFrom(&mmio_.value())
      .set_rx_threshold_level(0)
      .WriteTo(&mmio_.value());

  // Disable interrupts.
  DisableInterrupts();

  return zx::ok();
}

void DwI2c::handle_unknown_method(
    fidl::UnknownMethodMetadata<fuchsia_hardware_i2cimpl::Device> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {
  fdf::error("Unknown method {}", metadata.method_ordinal);
}

void DwI2c::GetMaxTransferSize(fdf::Arena& arena, GetMaxTransferSizeCompleter::Sync& completer) {
  completer.buffer(arena).ReplySuccess(kMaxTransfer);
}

void DwI2c::SetBitrate(SetBitrateRequestView request, fdf::Arena& arena,
                       SetBitrateCompleter::Sync& completer) {
  completer.buffer(arena).ReplyError(ZX_ERR_NOT_SUPPORTED);
}

zx::result<fdf::MmioBuffer> DwI2c::MapMmio(fdf::PDev& pdev) { return pdev.MapMmio(0); }

zx::result<> DwI2c::Start(fdf::DriverContext context) {
  inspector_.emplace(context.CreateInspector(this));
  InitInspect();

  auto incoming = std::shared_ptr<fdf::Namespace>(context.take_incoming());
  zx::result pdev_client_end =
      incoming->Connect<fuchsia_hardware_platform_device::Service::Device>("pdev");
  if (pdev_client_end.is_error()) {
    fdf::error("Failed to connect to pdev protocol: {}", pdev_client_end);
    return pdev_client_end.take_error();
  }

  fdf::PDev pdev{std::move(pdev_client_end.value())};

  // Connect to the power domain, clocks and reset. They are only enabled while the controller is
  // runtime powered (see PowerUp()).
  {
    zx::result domain_client =
        incoming->Connect<fuchsia_hardware_powerdomain::Service::Domain>("power-domain");
    if (domain_client.is_error()) {
      fdf::error("Failed to connect to power-domain: {}", domain_client.status_string());
      return domain_client.take_error();
    }
    powerdomain_ = fidl::WireSyncClient(std::move(domain_client.value()));
  }

  {
    zx::result clock_bus_client = incoming->Connect<fuchsia_hardware_clock::Service::Clock>("bus");
    if (clock_bus_client.is_error()) {
      fdf::error("Failed to connect to bus clock: {}", clock_bus_client.status_string());
      return clock_bus_client.take_error();
    }
    clock_bus_ = fidl::WireSyncClient(std::move(clock_bus_client.value()));
  }

  {
    zx::result clock_regs_client =
        incoming->Connect<fuchsia_hardware_clock::Service::Clock>("registers");
    if (clock_regs_client.is_error()) {
      fdf::error("Failed to connect to registers clock: {}", clock_regs_client.status_string());
      return clock_regs_client.take_error();
    }
    clock_regs_ = fidl::WireSyncClient(std::move(clock_regs_client.value()));
  }

  {
    zx::result reset_client = incoming->Connect<fuchsia_hardware_reset::Service::Reset>("reset");
    if (reset_client.is_error()) {
      fdf::error("Failed to connect to reset: {}", reset_client.status_string());
      return reset_client.take_error();
    }
    reset_ = fidl::WireSyncClient(std::move(reset_client.value()));
  }

  // Pin states are optional; the board only provides them when the controller has pinctrl.
  if (zx::result pin_states_client =
          incoming->Connect<fuchsia_hardware_pin::PinStatesService::Device>("pin-states-0");
      pin_states_client.is_ok()) {
    pin_states_ = fidl::WireSyncClient(std::move(pin_states_client.value()));
  }

  // The interrupt controller power domain vote is optional. The composite parent is absent when
  // the interrupt is routed directly to the GIC, and older interrupt controller drivers do not
  // offer the service, so probe the connection once and fall back to not voting. With
  // service_connect_validation, Connect() fails both when there is no interrupt-controller-0 parent
  // and when the parent does not offer the service; these can't be told apart here, so both are
  // logged at info. A parent that offers the service but fails the probe is logged at warn: with an
  // interrupt controller that powers down when idle, transactions would then time out.
  if (zx::result irq_controller_client =
          incoming->Connect<fuchsia_hardware_powerdomain::Service::Domain>(
              "interrupt-controller-0");
      irq_controller_client.is_error()) {
    fdf::info("No interrupt controller power domain ({}); not voting for it",
              irq_controller_client.status_string());
  } else {
    fidl::WireSyncClient irq_controller_domain(std::move(irq_controller_client.value()));
    if (auto result = irq_controller_domain->IsEnabled(); result.ok()) {
      irq_controller_domain_ = std::move(irq_controller_domain);
    } else {
      fdf::warn("Interrupt controller power domain is not available ({}); not voting for it",
                result.status_string());
    }
  }

  if (zx::result result = metadata_server_.ForwardAndServe(*outgoing(), dispatcher(), pdev);
      result.is_error()) {
    fdf::error("Failed to forward and serve metadata: {}", result);
    return result.take_error();
  }

  {
    zx::result mmio = MapMmio(pdev);
    if (mmio.is_error()) {
      fdf::error("Failed to map mmio: {}", mmio);
      return mmio.take_error();
    }
    mmio_.emplace(std::move(mmio.value()));
  }

  {
    zx::result interrupt = pdev.GetInterrupt(0);
    if (interrupt.is_error()) {
      fdf::error("Failed to get interrupt: {}", interrupt);
      return interrupt.take_error();
    }
    irq_ = std::move(interrupt.value());
    if (zx_status_t status = zx::port::create(ZX_PORT_BIND_TO_INTERRUPT, &irq_port_);
        status != ZX_OK) {
      fdf::error("Failed to create interrupt port: {}", zx_status_get_string(status));
      return zx::error(status);
    }
    if (zx_status_t status = irq_.bind(irq_port_, kIrqPortKey, 0); status != ZX_OK) {
      fdf::error("Failed to bind interrupt to port: {}", zx_status_get_string(status));
      return zx::error(status);
    }
  }

  // Power up and initialize the i2c host controller. This also validates the IP block and reads
  // the FIFO depths used by GetMaxTransferSize().
  if (zx::result result = PowerUp(); result.is_error()) {
    fdf::error("failed to initialize i2c host controller {}", result.status_value());
    return result.take_error();
  }
  auto power_down_on_failure = fit::defer([this]() { (void)PowerDown(); });

  if (auto result = ServeI2cImpl(); result.is_error()) {
    fdf::error("Failed to serve i2c impl fidl protocol: {}",
               zx_status_get_string(result.status_value()));
    return result.take_error();
  }

  if (auto result = CreateChildNode(); result.is_error()) {
    fdf::error("Failed to create child node: {}", zx_status_get_string(result.status_value()));
    return result.take_error();
  }

  power_down_on_failure.cancel();

  // Stay powered while the children bind and start issuing transactions, then runtime suspend once
  // the bus has been idle for the autosuspend delay.
  ScheduleAutosuspend();
  return zx::ok();
}

void DwI2c::Stop(fdf::StopCompleter completer) {
  autosuspend_task_.Cancel();
  // Make sure no transaction can power the controller up again.
  i2cimpl_bindings_.RemoveAll();
  if (powered_) {
    if (zx::result result = PowerDown(); result.is_error()) {
      fdf::warn("Failed to power down I2C controller on stop: {}", result);
    }
  }
  completer(zx::ok());
}

void DwI2c::SystemSuspend(fdf::SuspendCompleter completer) {
  autosuspend_task_.Cancel();
  // Even on failure the controller is no longer considered powered, and any failed release is
  // surfaced in HealthCheck as I2C_POWER_RELEASE_FAILED. Failing suspend would make the driver host
  // stop the driver (and its children) for no benefit, so only log the failure.
  if (powered_) {
    if (zx::result result = PowerDown(); result.is_error()) {
      fdf::warn("Failed to release all power votes on suspend: {}", result);
    }
  }
  completer(zx::ok());
}

void DwI2c::SystemResume(std::optional<fuchsia_power_broker::LeaseToken> pe_lease,
                         fdf::ResumeCompleter completer) {
  // Do not power up eagerly. The next transaction powers the controller up and reinitializes it.
  completer(zx::ok());
}

void DwI2c::set_autosuspend_delay(zx::duration delay) {
  autosuspend_delay_ = delay;
  // Transactions run synchronously on the driver dispatcher, so the controller is idle here.
  ScheduleAutosuspend();
}

void DwI2c::ScheduleAutosuspend() {
  autosuspend_task_.Cancel();
  if (!powered_ || autosuspend_delay_ == zx::duration::infinite()) {
    return;
  }
  if (zx_status_t status = autosuspend_task_.PostDelayed(dispatcher(), autosuspend_delay_);
      status != ZX_OK) {
    fdf::warn("Failed to schedule autosuspend: {}", zx_status_get_string(status));
  }
}

void DwI2c::OnAutosuspendTimeout() {
  // TaskClosureMethod only invokes this when the task is dispatched normally (ZX_OK), never when it
  // is cancelled by dispatcher shutdown. Stop() cancels the task in any case.
  if (!powered_) {
    return;
  }
  if (zx::result result = PowerDown(); result.is_error()) {
    fdf::warn("Failed to runtime suspend I2C controller: {}", result);
  }
}

zx::result<> DwI2c::AcquireResources(PowerStage& stage, std::string_view& failed_action) {
  auto check = [&failed_action](const auto& fidl_result, std::string_view action) -> zx::result<> {
    zx::result<> result = CheckFidlResult(fidl_result, action);
    if (result.is_error()) {
      failed_action = action;
    }
    return result;
  };

  if (zx::result result = check(powerdomain_->Enable(), "enable power domain"); result.is_error()) {
    return result;
  }
  stage = PowerStage::kPowerDomain;

  if (irq_controller_domain_.is_valid()) {
    if (zx::result result =
            check(irq_controller_domain_->Enable(), "enable interrupt controller power domain");
        result.is_error()) {
      return result;
    }
  }
  stage = PowerStage::kIrqController;

  // Enable the APB registers clock (pclk) before the I2C functional clock (ic_clk).
  if (zx::result result = check(clock_regs_->Enable(), "enable clock-registers");
      result.is_error()) {
    return result;
  }
  stage = PowerStage::kRegistersClock;

  if (zx::result result = check(clock_bus_->Enable(), "enable clock-bus"); result.is_error()) {
    return result;
  }
  stage = PowerStage::kBusClock;

  if (zx::result result = check(reset_->Deassert(), "deassert reset"); result.is_error()) {
    return result;
  }
  stage = PowerStage::kReset;

  // The pin configuration (including the pin function mux) may have been lost while the power
  // domain was off, so select the "default" state before touching the controller registers.
  if (zx::result result = SelectPinState(kDefaultPinState); result.is_error()) {
    failed_action = "select default pin state";
    return result;
  }
  return zx::ok();
}

zx::result<> DwI2c::ReleaseResources(PowerStage stage, std::string_view& failed_action) {
  zx::result<> result = zx::ok();
  auto check = [&result, &failed_action](const auto& fidl_result, std::string_view action) -> bool {
    zx::result<> step = CheckFidlResult(fidl_result, action);
    if (step.is_error()) {
      if (result.is_ok()) {
        result = step;
        failed_action = action;
      }
      return false;
    }
    return true;
  };

  bool clock_disable_failed = false;
  if (stage >= PowerStage::kBusClock) {
    if (!check(clock_bus_->Disable(), "disable clock-bus")) {
      clock_disable_failed = true;
    }
  }
  if (stage >= PowerStage::kRegistersClock) {
    if (!check(clock_regs_->Disable(), "disable clock-registers")) {
      clock_disable_failed = true;
    }
  }
  // Select the sleep pin state (if any) and hold the controller in reset while it is powered down.
  if (zx::result step = SelectPinState(kSleepPinState); step.is_error() && result.is_ok()) {
    result = step;
    failed_action = "select sleep pin state";
  }
  if (stage >= PowerStage::kReset) {
    (void)check(reset_->Assert(), "assert reset");
  }
  if (stage >= PowerStage::kIrqController && irq_controller_domain_.is_valid()) {
    (void)check(irq_controller_domain_->Disable(), "disable interrupt controller power domain");
  }
  // Never disable the power domain while a clock is still enabled.
  if (stage >= PowerStage::kPowerDomain && !clock_disable_failed) {
    (void)check(powerdomain_->Disable(), "disable power domain");
  }
  return result;
}

zx::result<> DwI2c::PowerUp() {
  if (powered_) {
    // Disarm autosuspend while the caller uses the controller; ScheduleAutosuspend() re-arms it.
    autosuspend_task_.Cancel();
    return zx::ok();
  }
  ZX_DEBUG_ASSERT(!autosuspend_task_.is_pending());

  PowerStage stage = PowerStage::kOff;
  std::string_view failed_action;
  if (zx::result<> result = AcquireResources(stage, failed_action); result.is_error()) {
    RecordPowerUpFailure(failed_action);
    std::string_view rollback_failed_action;
    if (ReleaseResources(stage, rollback_failed_action).is_error()) {
      RecordPowerReleaseFailure(rollback_failed_action);
    }
    return result;
  }

  // Register state is lost while the power domain is off, so always reinitialize.
  if (zx::result<> result = HostInit(); result.is_error()) {
    fdf::error("Failed to initialize i2c host controller: {}", result.status_string());
    RecordPowerUpFailure("HostInit failed");
    std::string_view rollback_failed_action;
    if (ReleaseResources(stage, rollback_failed_action).is_error()) {
      RecordPowerReleaseFailure(rollback_failed_action);
    }
    return result;
  }

  powered_ = true;
  ++power_up_count_;
  // The controller was just reinitialized cleanly, which disproves an earlier power-up failure.
  health_latch_.Clear(kReasonResumeFailed);
  return zx::ok();
}

void DwI2c::QuiesceController() {
  // Mask and clear all controller interrupts and disable the controller so that no interrupt is
  // left asserted towards the interrupt controller while power is removed. The interrupt object
  // stays bound to `irq_port_`; drain anything that was already queued.
  DisableInterrupts();
  ClearInterrupts();
  if (zx::result result = Disable(); result.is_error()) {
    fdf::warn("Failed to disable I2C controller before powering down: {}", result);
  }
  bool irq_needs_ack = false;
  DrainIrqPort(irq_needs_ack);
}

zx::result<> DwI2c::SelectPinState(std::string_view state) {
  if (!pin_states_.is_valid()) {
    return zx::ok();
  }
  const bool is_sleep = state == kSleepPinState;
  if (is_sleep && !has_sleep_pin_state_) {
    return zx::ok();
  }
  auto result = pin_states_->SelectState(fidl::StringView::FromExternal(state));
  if (!result.ok()) {
    if (result.is_peer_closed()) {
      pin_states_ = {};
      return zx::ok();
    }
    fdf::error("Failed to send SelectState({}) request: {}", state, result.status_string());
    return zx::error(result.status());
  }
  if (result->is_error()) {
    if (is_sleep && result->error_value() == ZX_ERR_NOT_FOUND) {
      // Boards are not required to provide a sleep state. Quietly skip it from now on. The pin
      // states protocol has no way to query the available states up front.
      has_sleep_pin_state_ = false;
      return zx::ok();
    }
    fdf::error("Failed to select {} pin state: {}", state,
               zx_status_get_string(result->error_value()));
    return zx::error(result->error_value());
  }
  return zx::ok();
}

zx::result<> DwI2c::PowerDown() {
  ZX_DEBUG_ASSERT(powered_);
  if (!powered_) {
    return zx::ok();
  }
  QuiesceController();

  // From here on the controller is considered unpowered and its registers are never touched,
  // whatever happens. Every resource is released without retries in reverse order, except that the
  // power domain is not disabled if a clock Disable failed; any release failure stays latched in
  // HealthCheck as I2C_POWER_RELEASE_FAILED because leaked votes are never retried.
  powered_ = false;
  std::string_view failed_action;
  zx::result<> result = ReleaseResources(PowerStage::kReset, failed_action);
  ++power_down_count_;
  if (result.is_error()) {
    RecordPowerReleaseFailure(failed_action);
  }
  return result;
}

void DwI2c::InitInspect() {
  // Values are only computed when Inspect is read. The callback runs on the driver dispatcher,
  // which serves the inspector.
  runtime_pm_node_ = inspector_->root().CreateLazyNode("runtime_pm", [this] {
    inspect::Inspector inspector;
    inspect::Node& root = inspector.GetRoot();
    root.RecordBool("powered", powered_);
    root.RecordBool("irq_controller_vote", powered_ && irq_controller_domain_.is_valid());
    root.RecordUint("power_up_count", power_up_count_);
    root.RecordUint("power_down_count", power_down_count_);
    root.RecordUint("power_up_failures", power_up_failures_);
    root.RecordUint("power_down_failures", power_down_failures_);
    return fpromise::make_ok_promise(std::move(inspector));
  });
}

std::vector<HealthDiagnosticItem> DwI2c::BuildCommonDiagnostics() const {
  return {
      HealthDiagnosticItem({.key = std::string(kDiagResourcesEnabled),
                            .value = HealthDiagnosticValue::WithBoolValue(powered_)}),
      HealthDiagnosticItem({.key = std::string(kDiagTimeoutCount),
                            .value = HealthDiagnosticValue::WithUintValue(timeout_count_)}),
      HealthDiagnosticItem({.key = std::string(kDiagTxAbortCount),
                            .value = HealthDiagnosticValue::WithUintValue(tx_abort_count_)}),
      HealthDiagnosticItem({.key = std::string(kDiagLastAbortSource),
                            .value = HealthDiagnosticValue::WithUintValue(last_abort_source_)}),
      HealthDiagnosticItem({.key = std::string(kDiagResumeFailureCount),
                            .value = HealthDiagnosticValue::WithUintValue(power_up_failures_)}),
      HealthDiagnosticItem({.key = std::string(kDiagPowerReleaseFailureCount),
                            .value = HealthDiagnosticValue::WithUintValue(power_down_failures_)}),
      HealthDiagnosticItem({.key = std::string(kDiagUnclockedReadCount),
                            .value = HealthDiagnosticValue::WithUintValue(unclocked_read_count_)})};
}

void DwI2c::HealthCheck(fuchsia_driver_framework::HealthCheckRequest request,
                        HealthCheckCompleter completer) {
  // Transact() blocks on irq_port_ (up to transfer_timeout_, default 1s) on this same synchronized
  // dispatcher, so a HealthCheck that arrives mid-transaction is delayed and never concurrent with
  // MMIO access. Because 1s exceeds the 250ms PING deadline, an actively wedged transfer surfaces
  // first as DISPATCHER_TIMEOUT at the framework layer and then reports I2C_TRANSACTION_TIMEOUT
  // (and I2C_SCL_STUCK_LOW if applicable) on the next poll once WaitForInterrupt() unwinds.
  if (request == HealthCheckRequest::kPing) {
    HealthCheckResponse response;
    health_latch_.MergeInto(response);
    response.diagnostics(BuildCommonDiagnostics());
    completer(zx::ok(std::move(response)));
    return;
  }

  if (request == HealthCheckRequest::kFast) {
    if (!powered_ || !mmio_.has_value()) {
      // The controller is runtime suspended (or system suspended), so its registers must not be
      // touched. Being powered down while idle is normal with runtime PM, and powering up just to
      // sample the registers would defeat it, so kFast falls back to what kPing reports: the
      // latched faults (e.g. a failed power-up or power-down) and the lifetime counters, with
      // resources_enabled == false. Faults are only detected while the controller is in use.
      HealthCheckResponse response;
      health_latch_.MergeInto(response);
      response.diagnostics(BuildCommonDiagnostics());
      completer(zx::ok(std::move(response)));
      return;
    }

    // Gate on CompTypeReg first: on real hardware an unclocked APB window can return 0/garbage or
    // fault, so skip reading the remaining controller registers unless CompTypeReg matches.
    const uint32_t comp_type = CompTypeReg::Get().ReadFrom(&mmio_.value()).reg_value();
    std::vector<HealthDiagnosticItem> common_diag;

    if (comp_type != kDwCompTypeNum) {
      ++unclocked_read_count_;
      // Only raise on the healthy -> fault edge so repeated kFast polls do not inflate
      // occurrence_count or reset first_observed.
      if (!HasLatchedCondition(kReasonUnclockedMmioRead)) {
        HealthCondition cond;
        cond.reason_code(std::string(kReasonUnclockedMmioRead));
        cond.status(HealthStatus::kUnhealthy);
        cond.message("Unclocked MMIO read detected (CompTypeReg != expected)");
        cond.diagnostics(
            {{HealthDiagnosticItem({.key = std::string(kDiagCompType),
                                    .value = HealthDiagnosticValue::WithUintValue(comp_type)}),
              HealthDiagnosticItem(
                  {.key = std::string(kDiagExpectedCompType),
                   .value = HealthDiagnosticValue::WithUintValue(kDwCompTypeNum)})}});
        health_latch_.Raise(std::move(cond));
      }
      common_diag = BuildCommonDiagnostics();
      common_diag.push_back(
          HealthDiagnosticItem({.key = std::string(kDiagCompType),
                                .value = HealthDiagnosticValue::WithUintValue(comp_type)}));
    } else {
      // A correct CompTypeReg read is direct proof the MMIO window is clocked again, which is the
      // same evidence HostInit() clears this condition on.
      health_latch_.Clear(kReasonUnclockedMmioRead);

      const uint32_t enable_status = EnableStatusReg::Get().ReadFrom(&mmio_.value()).reg_value();
      const uint32_t status = StatusReg::Get().ReadFrom(&mmio_.value()).reg_value();
      const RawInterruptStatusReg raw_intr = RawInterruptStatusReg::Get().ReadFrom(&mmio_.value());
      const uint32_t tx_abrt_source = TxAbrtSourceReg::Get().ReadFrom(&mmio_.value()).reg_value();

      // WaitForInterrupt() is the primary detector during transfers; check here defensively for an
      // idle bus held low, guarding with HasLatchedCondition so repeated polls do not re-raise.
      if (raw_intr.scl_stuck_low() && !HasLatchedCondition(kReasonSclStuckLow)) {
        RaiseSclStuckLow(raw_intr.reg_value());
      }
      // Deliberately no Clear(kReasonSclStuckLow) here: SCL_STUCK_AT_LOW is a sticky status bit
      // that ClearInterrupts() wipes at the end of every transfer attempt, so a clear sample is not
      // evidence the bus recovered. Recovery is proven the same way Transact() proves it: by a
      // transfer completing on the bus (Transact() then clears the whole fault set).

      common_diag = BuildCommonDiagnostics();
      common_diag.push_back(
          HealthDiagnosticItem({.key = std::string(kDiagCompType),
                                .value = HealthDiagnosticValue::WithUintValue(comp_type)}));
      common_diag.push_back(
          HealthDiagnosticItem({.key = std::string(kDiagEnableStatus),
                                .value = HealthDiagnosticValue::WithUintValue(enable_status)}));
      common_diag.push_back(
          HealthDiagnosticItem({.key = std::string(kDiagStatus),
                                .value = HealthDiagnosticValue::WithUintValue(status)}));
      common_diag.push_back(HealthDiagnosticItem(
          {.key = std::string(kDiagRawIntrStat),
           .value = HealthDiagnosticValue::WithUintValue(raw_intr.reg_value())}));
      common_diag.push_back(
          HealthDiagnosticItem({.key = std::string(kDiagTxAbrtSource),
                                .value = HealthDiagnosticValue::WithUintValue(tx_abrt_source)}));
    }

    HealthCheckResponse response;
    response.diagnostics(std::move(common_diag));
    health_latch_.MergeInto(response);
    completer(zx::ok(std::move(response)));
    return;
  }

  completer(zx::error(HealthCheckError::kNotSupported));
}

zx::result<> DwI2c::ServeI2cImpl() {
  auto handler = fuchsia_hardware_i2cimpl::Service::InstanceHandler(
      {.device = i2cimpl_bindings_.CreateHandler(this, fdf::Dispatcher::GetCurrent()->get(),
                                                 fidl::kIgnoreBindingClosure)});

  zx::result result = outgoing()->AddService<fuchsia_hardware_i2cimpl::Service>(std::move(handler));
  if (result.is_error()) {
    fdf::error("Failed to add I2C impl service to outgoing: {}", result);
    return result.take_error();
  }

  return zx::ok();
}

zx::result<> DwI2c::CreateChildNode() {
  zx::result controller_endpoints =
      fidl::CreateEndpoints<fuchsia_driver_framework::NodeController>();
  if (!controller_endpoints.is_ok()) {
    fdf::error("Failed to create controller endpoints: {}", controller_endpoints);
    return controller_endpoints.take_error();
  }

  std::vector<fuchsia_driver_framework::Offer> offers = {
      fdf::MakeOffer2<fuchsia_hardware_i2cimpl::Service>(component::kDefaultInstance),
  };
  if (std::optional offer = metadata_server_.CreateOffer(); offer.has_value()) {
    offers.push_back(std::move(offer.value()));
  }

  zx::result child =
      AddChild(kChildNodeName, std::vector<fuchsia_driver_framework::NodeProperty2>{}, offers);
  if (child.is_error()) {
    fdf::error("Failed to add child: {}", child);
    return child.take_error();
  }
  child_controller_.Bind(std::move(child.value()));

  return zx::ok();
}

}  // namespace dw_i2c

FUCHSIA_DRIVER_EXPORT2(dw_i2c::DwI2c);
