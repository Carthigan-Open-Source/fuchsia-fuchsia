// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fit/defer.h>
#include <lib/sync/cpp/completion.h>
#include <zircon/rights.h>

#include <array>
#include <atomic>
#include <cstdint>
#include <memory>
#include <thread>

#include "src/devices/block/drivers/ufs/transfer_request_descriptor.h"
#include "src/devices/block/drivers/ufs/upiu/descriptors.h"
#include "src/devices/block/drivers/ufs/upiu/upiu_transactions.h"
#include "unit-lib.h"
#include "zircon/errors.h"

namespace ufs {
using namespace ufs_mock_device;

using RequestProcessorTest = UfsTest;

TEST_F(RequestProcessorTest, RequestListCreate) {
  auto request_list =
      RequestList::Create(mock_device_.GetFakeBti().borrow(), kMaxTransferRequestListSize,
                          sizeof(TransferRequestDescriptor));

  // Check list size
  ASSERT_EQ(request_list->GetSlotCount(), kMaxTransferRequestListSize);

  // Check request list slots
  for (uint8_t i = 0; i < kMaxTransferRequestListSize; ++i) {
    auto &slot = request_list->GetSlot(i);
    ASSERT_EQ(slot.state, SlotState::kFree);
    ASSERT_TRUE(slot.command_descriptor_io);
  }
}

TEST_F(RequestProcessorTest, RingRequestDoorbell) {
  dut_->GetTransferRequestProcessor().DisableCompletion();

  // Reuse the command descriptor in admin slot.
  auto slot_num = ReserveAdminSlot();
  ASSERT_TRUE(slot_num.is_ok());

  {
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    auto &slot =
        dut_->GetTransferRequestProcessor().GetRequestListLocked().GetSlot(slot_num.value());
    ASSERT_EQ(slot.state, SlotState::kReserved);
    slot.completion_cb = [](zx_status_t) {};
  }

  RingRequestDoorbell<ufs::TransferRequestProcessor>(slot_num.value());
  {
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    auto &slot =
        dut_->GetTransferRequestProcessor().GetRequestListLocked().GetSlot(slot_num.value());
    ASSERT_EQ(slot.state, SlotState::kScheduled);
  }

  dut_->GetTransferRequestProcessor().EnableCompletion();
  auto wait_for_slot_freed = [&]() -> bool {
    dut_->GetTransferRequestProcessor().ProcessCompletionOfAdminRequests();
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    return dut_->GetTransferRequestProcessor()
               .GetRequestListLocked()
               .GetSlot(slot_num.value())
               .state == SlotState::kFree;
  };
  ASSERT_OK(dut_->WaitWithTimeout(wait_for_slot_freed, zx::sec(10),
                                  "Timeout waiting for slot to be freed", zx::msec(100)));
}

TEST_F(RequestProcessorTest, FillDescriptorAndSendRequest) {
  dut_->GetTransferRequestProcessor().DisableCompletion();

  auto slot_num = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_TRUE(slot_num.is_ok());

  {
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    auto &slot =
        dut_->GetTransferRequestProcessor().GetRequestListLocked().GetSlot(slot_num.value());
    ASSERT_EQ(slot.state, SlotState::kReserved);
    slot.completion_cb = [](zx_status_t) {};
  }

  DataDirection data_dir = DataDirection::kHostToDevice;
  constexpr uint16_t response_offset = 0x12;
  constexpr uint16_t response_length = 0x34;
  constexpr uint16_t prdt_offset = 0x56;
  constexpr uint16_t prdt_entry_count = 0x78;
  ASSERT_EQ(TransferFillDescriptorAndSendRequest(slot_num.value(), data_dir, response_offset,
                                                 response_length, prdt_offset, prdt_entry_count)
                .status_value(),
            ZX_OK);

  {
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    auto &slot =
        dut_->GetTransferRequestProcessor().GetRequestListLocked().GetSlot(slot_num.value());
    ASSERT_EQ(slot.state, SlotState::kScheduled);
  }

  dut_->GetTransferRequestProcessor().EnableCompletion();

  // Wait for request slot to be freed.
  auto wait_for_slot_freed = [&]() -> bool {
    dut_->GetTransferRequestProcessor().ProcessCompletionOfAdminRequests();
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    return dut_->GetTransferRequestProcessor()
               .GetRequestListLocked()
               .GetSlot(slot_num.value())
               .state == SlotState::kFree;
  };
  ASSERT_OK(dut_->WaitWithTimeout(wait_for_slot_freed, zx::sec(10),
                                  "Timeout waiting for slot to be freed", zx::msec(100)));

  // Check Utp Transfer Request Descriptor
  {
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    auto descriptor = dut_->GetTransferRequestProcessor()
                          .GetRequestListLocked()
                          .GetRequestDescriptor<TransferRequestDescriptor>(slot_num.value());
    EXPECT_EQ(descriptor->command_type(), kCommandTypeUfsStorage);
    EXPECT_EQ(descriptor->data_direction(), data_dir);
    EXPECT_EQ(descriptor->interrupt(), 1U);
    EXPECT_EQ(descriptor->ce(), 0U);                      // Crypto is not supported
    EXPECT_EQ(descriptor->cci(), 0U);                     // Crypto is not supported
    EXPECT_EQ(descriptor->data_unit_number_lower(), 0U);  // Crypto is not supported
    EXPECT_EQ(descriptor->data_unit_number_upper(), 0U);  // Crypto is not supported

    zx_paddr_t paddr = dut_->GetTransferRequestProcessor()
                           .GetRequestListLocked()
                           .GetSlot(slot_num.value())
                           .command_descriptor_io->phys();
    EXPECT_EQ(descriptor->utp_command_descriptor_base_address(), paddr & UINT32_MAX);
    EXPECT_EQ(descriptor->utp_command_descriptor_base_address_upper(),
              static_cast<uint32_t>(paddr >> 32));
    constexpr uint16_t kDwordSize = 4;
    EXPECT_EQ(descriptor->response_upiu_offset(), uint32_t{response_offset / kDwordSize});
    EXPECT_EQ(descriptor->response_upiu_length(), uint32_t{response_length / kDwordSize});
    EXPECT_EQ(descriptor->prdt_offset(), uint32_t{prdt_offset / kDwordSize});
    EXPECT_EQ(descriptor->prdt_length(), uint32_t{prdt_entry_count});
  }
}

TEST_F(RequestProcessorTest, SendQueryUpiu) {
  ReadAttributeUpiu request(Attributes::bBootLunEn);
  auto response = dut_->GetTransferRequestProcessor().SendQueryRequestUpiu(request);
  ASSERT_OK(response);

  // Check that the Request UPIU is copied into the command descriptor.
  constexpr uint8_t slot_num = kAdminCommandSlotNumber;
  AbstractUpiu command_descriptor([&]() {
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    return dut_->GetTransferRequestProcessor().GetRequestListLocked().GetDescriptorBuffer(slot_num);
  }());
  ASSERT_EQ(memcmp(request.GetData(), command_descriptor.GetData(), sizeof(QueryRequestUpiuData)),
            0);

  // Check response
  ASSERT_EQ(response->GetHeader().trans_code(), UpiuTransactionCodes::kQueryResponse);
  ASSERT_EQ(response->GetHeader().function,
            static_cast<uint8_t>(QueryFunction::kStandardReadRequest));
  ASSERT_EQ(response->GetHeader().response, UpiuHeaderResponseCode::kTargetSuccess);
  ASSERT_EQ(response->GetHeader().data_segment_length, 0);
  ASSERT_EQ(response->GetHeader().flags, 0);
  ASSERT_EQ(response->GetOpcode(), static_cast<uint8_t>(QueryOpcode::kReadAttribute));
  ASSERT_EQ(response->GetIdn(), static_cast<uint8_t>(Attributes::bBootLunEn));
  ASSERT_EQ(response->GetIndex(), 0);
}

TEST_F(RequestProcessorTest, SendQueryUpiuException) {
  dut_->GetTransferRequestProcessor().DisableCompletion();

  ReadAttributeUpiu request(Attributes::bBootLunEn);
  dut_->GetTransferRequestProcessor().SetTimeout(zx::msec(100));
  auto response = dut_->GetTransferRequestProcessor().SendQueryRequestUpiu(request);
  ASSERT_EQ(response.status_value(), ZX_ERR_TIMED_OUT);

  dut_->GetTransferRequestProcessor().EnableCompletion();
  dut_->GetTransferRequestProcessor().SetTimeout(kCommandTimeout);
  dut_->GetTransferRequestProcessor().ProcessCompletionOfIoRequests();

  // Hook the query request handler to set a response error
  mock_device_.GetTransferRequestProcessor().SetHook(
      UpiuTransactionCodes::kQueryRequest,
      [](UfsMockDevice &mock_device, CommandDescriptorData command_descriptor_data) {
        QueryRequestUpiuData *request_upiu = reinterpret_cast<QueryRequestUpiuData *>(
            command_descriptor_data.command_upiu_base_addr);
        QueryResponseUpiuData *response_upiu = reinterpret_cast<QueryResponseUpiuData *>(
            command_descriptor_data.response_upiu_base_addr);

        response_upiu->opcode = request_upiu->opcode;
        response_upiu->idn = request_upiu->idn;
        response_upiu->index = request_upiu->index;
        response_upiu->selector = request_upiu->selector;

        // Set response error
        response_upiu->header.response = UpiuHeaderResponseCode::kTargetFailure;

        return mock_device.GetQueryRequestProcessor().HandleQueryRequest(*request_upiu,
                                                                         *response_upiu);
      });

  dut_->GetTransferRequestProcessor().SetTimeout(kCommandTimeout);
  response = dut_->GetTransferRequestProcessor().SendQueryRequestUpiu(request);
  ASSERT_EQ(response.status_value(), ZX_ERR_BAD_STATE);
}

TEST_F(RequestProcessorTest, SendNopUpiu) {
  NopOutUpiu nop_out_upiu;
  auto nop_in =
      dut_->GetTransferRequestProcessor().SendRequestUpiu<NopOutUpiu, NopInUpiu>(nop_out_upiu);
  ASSERT_OK(nop_in);

  // Check that the nop out UPIU is copied into the command descriptor.
  constexpr uint8_t slot_num = kAdminCommandSlotNumber;
  AbstractUpiu command_descriptor([&]() {
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    return dut_->GetTransferRequestProcessor().GetRequestListLocked().GetDescriptorBuffer(slot_num);
  }());
  ASSERT_EQ(memcmp(nop_out_upiu.GetData(), command_descriptor.GetData(), sizeof(NopOutUpiuData)),
            0);

  // Check response
  ASSERT_EQ(nop_in->GetHeader().trans_code(), UpiuTransactionCodes::kNopIn);
  ASSERT_EQ(nop_in->GetHeader().function, 0);
  ASSERT_EQ(nop_in->GetHeader().response, UpiuHeaderResponseCode::kTargetSuccess);
  ASSERT_EQ(nop_in->GetHeader().data_segment_length, 0);
  ASSERT_EQ(nop_in->GetHeader().flags, 0);
}

TEST_F(RequestProcessorTest, SendNopUpiuException) {
  dut_->GetTransferRequestProcessor().DisableCompletion();

  NopOutUpiu nop_out_upiu;
  dut_->GetTransferRequestProcessor().SetTimeout(zx::msec(100));
  auto nop_in =
      dut_->GetTransferRequestProcessor().SendRequestUpiu<NopOutUpiu, NopInUpiu>(nop_out_upiu);
  ASSERT_EQ(nop_in.status_value(), ZX_ERR_TIMED_OUT);

  dut_->GetTransferRequestProcessor().EnableCompletion();
  dut_->ProcessIoCompletions();

  // Enable completion interrupt
  InterruptEnableReg::Get()
      .ReadFrom(mock_device_.GetRegisters())
      .set_utp_transfer_request_completion_enable(true)
      .WriteTo(mock_device_.GetRegisters());

  // Hook the nop out handler to set a response error
  mock_device_.GetTransferRequestProcessor().SetHook(
      UpiuTransactionCodes::kNopOut,
      [](UfsMockDevice &mock_device, CommandDescriptorData command_descriptor_data) {
        NopInUpiuData *nop_in_upiu =
            reinterpret_cast<NopInUpiuData *>(command_descriptor_data.response_upiu_base_addr);
        nop_in_upiu->header.data_segment_length = 0;
        nop_in_upiu->header.flags = 0;
        nop_in_upiu->header.response = UpiuHeaderResponseCode::kTargetFailure;
        return ZX_OK;
      });

  dut_->GetTransferRequestProcessor().SetTimeout(kCommandTimeout);
  nop_in = dut_->GetTransferRequestProcessor().SendRequestUpiu<NopOutUpiu, NopInUpiu>(nop_out_upiu);
  ASSERT_EQ(nop_in.status_value(), ZX_ERR_BAD_STATE);

  // Send Nop-out UPIU when the admin slot is full.
  ASSERT_OK(ReserveAdminSlot());
  nop_in = dut_->GetTransferRequestProcessor().SendRequestUpiu<NopOutUpiu, NopInUpiu>(nop_out_upiu);
  ASSERT_EQ(nop_in.status_value(), ZX_ERR_NO_RESOURCES);
}

TEST_F(RequestProcessorTest, SendRequestUpiuWithAdminSlotIsFull) {
  // Reserve admin slot.
  ASSERT_OK(ReserveAdminSlot());

  // Make request UPIU
  NopOutUpiu nop_out_upiu;
  auto nop_in =
      dut_->GetTransferRequestProcessor().SendRequestUpiu<NopOutUpiu, NopInUpiu>(nop_out_upiu);
  ASSERT_EQ(nop_in.status_value(), ZX_ERR_NO_RESOURCES);
}

TEST_F(RequestProcessorTest, SendRequestUsingSlot) {
  constexpr uint8_t kTestLun = 0;

  auto slot = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_OK(slot);

  // Send scsi command with SendIoScsiCmd()
  uint8_t cdb_buffer[6] = {};
  auto cdb = reinterpret_cast<scsi::TestUnitReadyCDB *>(cdb_buffer);
  cdb->opcode = scsi::Opcode::TEST_UNIT_READY;

  ScsiCommandUpiu upiu(cdb_buffer, sizeof(*cdb), DataDirection::kNone);
  sync_completion_t complete;
  zx_status_t completion_status = ZX_OK;
  dut_->GetTransferRequestProcessor().SendIoScsiCmd(
      upiu, kTestLun, slot.value(), zx::unowned_vmo(), 0, 0,
      [&complete, &completion_status](zx_status_t status) {
        completion_status = status;
        sync_completion_signal(&complete);
      });
  ASSERT_OK(sync_completion_wait(&complete, ZX_TIME_INFINITE));
  ASSERT_OK(completion_status);

  // Check that the SCSI UPIU is copied into the command descriptor.
  AbstractUpiu command_descriptor([&]() {
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    return dut_->GetTransferRequestProcessor().GetRequestListLocked().GetDescriptorBuffer(
        slot.value());
  }());

  ASSERT_EQ(memcmp(upiu.GetData(), command_descriptor.GetData(), sizeof(CommandUpiuData)), 0);

  // Check response
  const uint16_t response_offset = upiu.GetResponseOffset();
  void *response_buf;
  {
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    response_buf = dut_->GetTransferRequestProcessor().GetRequestListLocked().GetDescriptorBuffer(
        slot.value(), response_offset);
  }
  ResponseUpiu response(response_buf);
  EXPECT_EQ(response.GetHeader().trans_code(), UpiuTransactionCodes::kResponse);
  EXPECT_EQ(response.GetHeader().status, static_cast<uint8_t>(scsi::StatusCode::GOOD));
  EXPECT_EQ(response.GetHeader().response, UpiuHeaderResponseCode::kTargetSuccess);
}

TEST_F(RequestProcessorTest, SendRequestUsingSlotStallIsNotAbortedAndCompletesLate) {
  constexpr uint8_t kTestLun = 0;

  std::atomic<uint32_t> utrlclr_writes{0};
  sync_completion_t complete;
  zx_status_t completion_status = ZX_OK;
  InterruptEnableReg::Get()
      .ReadFrom(mock_device_.GetRegisters())
      .set_utp_transfer_request_completion_enable(false)
      .WriteTo(mock_device_.GetRegisters());
  dut_->GetTransferRequestProcessor().SetTimeout(zx::msec(10));
  auto cleanup = fit::defer([this] {
    InterruptEnableReg::Get()
        .ReadFrom(mock_device_.GetRegisters())
        .set_utp_transfer_request_completion_enable(true)
        .WriteTo(mock_device_.GetRegisters());
    if (!driver_stopped_) {
      driver_stopped_ = true;
      EXPECT_OK(driver_test().StopDriver());
    }
    mock_device_.GetScsiCommandProcessor().Reset();
    mock_device_.GetRegisterMmioProcessor().Reset();
  });

  auto slot = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_OK(slot);

  mock_device_.GetScsiCommandProcessor().SetHook(
      scsi::Opcode::TEST_UNIT_READY,
      [](UfsMockDevice &mock_device, CommandUpiuData &command_upiu, ResponseUpiuData &response_upiu,
         cpp20::span<PhysicalRegionDescriptionTableEntry> &prdt_upius) {
        return zx::error(ZX_ERR_TIMED_OUT);
      });
  mock_device_.GetRegisterMmioProcessor().SetHook(
      RegisterMap::kUTRLCLR, [&](UfsMockDevice &mock_device, uint32_t value) {
        utrlclr_writes.fetch_add(1);
        RegisterMmioProcessor::DefaultUTRLCLRHandler(mock_device, value);
      });

  uint8_t cdb_buffer[6] = {};
  auto cdb = reinterpret_cast<scsi::TestUnitReadyCDB *>(cdb_buffer);
  cdb->opcode = scsi::Opcode::TEST_UNIT_READY;

  ScsiCommandUpiu upiu(cdb_buffer, sizeof(*cdb), DataDirection::kNone);
  dut_->GetTransferRequestProcessor().SendIoScsiCmd(
      upiu, kTestLun, slot.value(), zx::unowned_vmo(), 0, 0,
      [&complete, &completion_status](zx_status_t status) {
        completion_status = status;
        sync_completion_signal(&complete);
      });

  // Several timeout checks past the command timeout: the I/O slot logs on each expired deadline
  // and is never aborted (no UTRLCLR, no completion, UTRLDBR still set).
  for (int i = 0; i < 3; ++i) {
    zx::nanosleep(zx::deadline_after(zx::msec(20)));
    EXPECT_EQ(dut_->GetTransferRequestProcessor().ProcessCompletionOfIoRequests(), 0u);
  }
  EXPECT_FALSE(sync_completion_signaled(&complete));
  EXPECT_EQ(utrlclr_writes.load(), 0u);
  EXPECT_GE(dut_->GetTransferRequestProcessor().GetTimeoutLogCountForTesting(), 3u);
  {
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    const RequestSlot &req_slot =
        dut_->GetTransferRequestProcessor().GetRequestListLocked().GetSlot(slot.value());
    EXPECT_EQ(req_slot.state, SlotState::kScheduled);
    EXPECT_TRUE(req_slot.stalled);
  }
  EXPECT_EQ(dut_->GetTransferRequestProcessor().GetStalledSlotCount(), 1u);
  EXPECT_NE(UtrListDoorBellReg::Get().ReadFrom(&dut_->GetMmio()).door_bell() & (1u << slot.value()),
            0u);

  // Verify the stall latched UFS_IO_SLOT_TIMEOUT (DEGRADED) exactly once across repeated stall
  // log intervals.
  driver_test().runtime().RunUntilIdle();
  auto health_result = RunHealthCheck(fuchsia_driver_framework::HealthCheckRequest::kPing);
  ASSERT_TRUE(health_result.is_ok());
  auto cond = FindHealthCondition(health_result.value(), kReasonIoSlotTimeout);
  ASSERT_NE(cond, nullptr);
  EXPECT_EQ(cond->status(), fuchsia_driver_framework::HealthStatus::kDegraded);
  EXPECT_EQ(cond->occurrence_count(), 1u);
  EXPECT_EQ(GetHealthDiagUint(health_result.value(), kDiagStalledIoSlotCount), 1u);
  EXPECT_EQ(GetHealthDiagUint(health_result.value(), kDiagIoTimeoutCount), 1u);

  // Simulate late hardware completion clearing UTRLDBR and setting OCS = kSuccess.
  mock_device_.GetScsiCommandProcessor().Reset();
  {
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    auto *desc = dut_->GetTransferRequestProcessor()
                     .GetRequestListLocked()
                     .GetRequestDescriptor<TransferRequestDescriptor>(slot.value());
    desc->set_interrupt(false);
    ASSERT_OK(mock_device_.GetTransferRequestProcessor().HandleTransferRequest(*desc));
  }
  const uint32_t doorbell =
      UtrListDoorBellReg::Get().ReadFrom(mock_device_.GetRegisters()).door_bell() &
      ~(1u << slot.value());
  UtrListDoorBellReg::Get().FromValue(doorbell).WriteTo(mock_device_.GetRegisters());

  EXPECT_EQ(dut_->GetTransferRequestProcessor().ProcessCompletionOfIoRequests(), 1u);
  ASSERT_OK(sync_completion_wait(&complete, ZX_TIME_INFINITE));
  ASSERT_EQ(completion_status, ZX_OK);
  {
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    const RequestSlot &req_slot =
        dut_->GetTransferRequestProcessor().GetRequestListLocked().GetSlot(slot.value());
    EXPECT_EQ(req_slot.state, SlotState::kFree);
    EXPECT_FALSE(req_slot.stalled);
  }
  EXPECT_EQ(dut_->GetTransferRequestProcessor().GetStalledSlotCount(), 0u);

  driver_test().runtime().RunUntilIdle();
  auto health_result_2 = RunHealthCheck(fuchsia_driver_framework::HealthCheckRequest::kPing);
  ASSERT_TRUE(health_result_2.is_ok());
  EXPECT_TRUE(!health_result_2.value().conditions().has_value() ||
              health_result_2.value().conditions()->empty());
  EXPECT_EQ(GetHealthDiagUint(health_result_2.value(), kDiagStalledIoSlotCount), 0u);
}

TEST_F(RequestProcessorTest, SiblingCompletionDoesNotReclaimTimedOutSlotOrClearFault) {
  constexpr uint8_t kTestLun = 0;

  // Mask UTR completion interrupts so the sibling slot's immediate mock completion does not wake
  // the background I/O worker before the timed-out slot's deadline expires.
  InterruptEnableReg::Get()
      .ReadFrom(mock_device_.GetRegisters())
      .set_utp_transfer_request_completion_enable(false)
      .WriteTo(mock_device_.GetRegisters());
  dut_->GetTransferRequestProcessor().SetTimeout(zx::msec(10));
  auto cleanup = fit::defer([this] {
    dut_->GetTransferRequestProcessor().SetTimeout(kCommandTimeout);
    mock_device_.GetScsiCommandProcessor().Reset();
    InterruptEnableReg::Get()
        .ReadFrom(mock_device_.GetRegisters())
        .set_utp_transfer_request_completion_enable(true)
        .WriteTo(mock_device_.GetRegisters());
  });

  auto timed_out_slot = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_OK(timed_out_slot);
  auto sibling_slot = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_OK(sibling_slot);

  mock_device_.GetScsiCommandProcessor().SetHook(
      scsi::Opcode::TEST_UNIT_READY,
      [target_tag = timed_out_slot.value()](
          UfsMockDevice &mock_device, CommandUpiuData &command_upiu,
          ResponseUpiuData &response_upiu,
          cpp20::span<PhysicalRegionDescriptionTableEntry> &prdt_upius)
          -> zx::result<std::vector<uint8_t>> {
        if (command_upiu.header.task_tag == target_tag) {
          return zx::error(ZX_ERR_TIMED_OUT);
        }
        return ufs_mock_device::ScsiCommandProcessor::DefaultTestUnitReadyHandler(
            mock_device, command_upiu, response_upiu, prdt_upius);
      });

  uint8_t cdb_buffer[6] = {};
  auto cdb = reinterpret_cast<scsi::TestUnitReadyCDB *>(cdb_buffer);
  cdb->opcode = scsi::Opcode::TEST_UNIT_READY;
  ScsiCommandUpiu upiu(cdb_buffer, sizeof(*cdb), DataDirection::kNone);

  sync_completion_t timed_out_done;
  zx_status_t timed_out_status = ZX_ERR_INTERNAL;
  dut_->GetTransferRequestProcessor().SendIoScsiCmd(
      upiu, kTestLun, timed_out_slot.value(), zx::unowned_vmo(), 0, 0,
      [&timed_out_done, &timed_out_status](zx_status_t status) {
        timed_out_status = status;
        sync_completion_signal(&timed_out_done);
      });

  sync_completion_t sibling_done;
  zx_status_t sibling_status = ZX_ERR_INTERNAL;
  dut_->GetTransferRequestProcessor().SendIoScsiCmd(
      upiu, kTestLun, sibling_slot.value(), zx::unowned_vmo(), 0, 0,
      [&sibling_done, &sibling_status](zx_status_t status) {
        sibling_status = status;
        sync_completion_signal(&sibling_done);
      });

  zx::nanosleep(zx::deadline_after(zx::msec(20)));
  // Extend the re-armed stall-log deadline so a subsequent sibling completion runs while
  // |timed_out_slot| is stalled with a future deadline.
  dut_->GetTransferRequestProcessor().SetTimeout(zx::sec(10));
  ASSERT_EQ(dut_->GetTransferRequestProcessor().ProcessCompletionOfIoRequests(), 1u);

  EXPECT_FALSE(sync_completion_signaled(&timed_out_done));
  ASSERT_OK(sync_completion_wait(&sibling_done, ZX_TIME_INFINITE));
  EXPECT_OK(sibling_status);
  EXPECT_EQ(dut_->GetTransferRequestProcessor().GetStalledSlotCount(), 1u);

  // Even when another sibling completes during |timed_out_slot|'s re-armed deadline window,
  // ProcessCompletionOfIoRequests() must not clear UFS_IO_SLOT_TIMEOUT while |timed_out_slot|
  // remains stalled.
  auto sibling_slot_2 = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_OK(sibling_slot_2);
  sync_completion_t sibling_2_done;
  zx_status_t sibling_2_status = ZX_ERR_INTERNAL;
  dut_->GetTransferRequestProcessor().SendIoScsiCmd(
      upiu, kTestLun, sibling_slot_2.value(), zx::unowned_vmo(), 0, 0,
      [&sibling_2_done, &sibling_2_status](zx_status_t status) {
        sibling_2_status = status;
        sync_completion_signal(&sibling_2_done);
      });
  ASSERT_EQ(dut_->GetTransferRequestProcessor().ProcessCompletionOfIoRequests(), 1u);
  ASSERT_OK(sync_completion_wait(&sibling_2_done, ZX_TIME_INFINITE));
  EXPECT_OK(sibling_2_status);

  EXPECT_EQ(dut_->GetTransferRequestProcessor().GetStalledSlotCount(), 1u);
  driver_test().runtime().RunUntilIdle();
  auto health_result = RunHealthCheck(fuchsia_driver_framework::HealthCheckRequest::kPing);
  ASSERT_TRUE(health_result.is_ok());
  auto cond = FindHealthCondition(health_result.value(), kReasonIoSlotTimeout);
  ASSERT_NE(cond, nullptr);
  EXPECT_EQ(GetHealthDiagUint(health_result.value(), kDiagStalledIoSlotCount), 1u);

  // Complete |timed_out_slot| late and verify the fault clears once all stalled slots finish.
  mock_device_.GetScsiCommandProcessor().Reset();
  {
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    auto *desc = dut_->GetTransferRequestProcessor()
                     .GetRequestListLocked()
                     .GetRequestDescriptor<TransferRequestDescriptor>(timed_out_slot.value());
    desc->set_interrupt(false);
    ASSERT_OK(mock_device_.GetTransferRequestProcessor().HandleTransferRequest(*desc));
  }
  const uint32_t doorbell =
      UtrListDoorBellReg::Get().ReadFrom(mock_device_.GetRegisters()).door_bell() &
      ~(1u << timed_out_slot.value());
  UtrListDoorBellReg::Get().FromValue(doorbell).WriteTo(mock_device_.GetRegisters());
  ASSERT_EQ(dut_->GetTransferRequestProcessor().ProcessCompletionOfIoRequests(), 1u);
  ASSERT_OK(sync_completion_wait(&timed_out_done, ZX_TIME_INFINITE));
  EXPECT_OK(timed_out_status);
  EXPECT_EQ(dut_->GetTransferRequestProcessor().GetStalledSlotCount(), 0u);

  driver_test().runtime().RunUntilIdle();
  auto health_result_2 = RunHealthCheck(fuchsia_driver_framework::HealthCheckRequest::kPing);
  ASSERT_TRUE(health_result_2.is_ok());
  EXPECT_TRUE(!health_result_2.value().conditions().has_value() ||
              health_result_2.value().conditions()->empty());
}

TEST_F(RequestProcessorTest, SendScsiUpiu) {
  constexpr uint8_t kTestLun = 0;

  // Send scsi command with SendScsiUpiu()
  uint8_t cdb_buffer[6] = {};
  auto cdb = reinterpret_cast<scsi::TestUnitReadyCDB *>(cdb_buffer);
  cdb->opcode = scsi::Opcode::TEST_UNIT_READY;

  ScsiCommandUpiu upiu(cdb_buffer, sizeof(*cdb), DataDirection::kNone);
  auto response_or = dut_->GetTransferRequestProcessor().SendAdminScsiCmd(upiu, kTestLun);
  ASSERT_OK(response_or);

  // Check that the SCSI UPIU is copied into the command descriptor.
  AbstractUpiu command_descriptor([&]() {
    std::lock_guard<std::mutex> lock(dut_->GetTransferRequestProcessor().GetSlotLock());
    return dut_->GetTransferRequestProcessor().GetRequestListLocked().GetDescriptorBuffer(
        kAdminCommandSlotNumber);
  }());
  ASSERT_EQ(memcmp(upiu.GetData(), command_descriptor.GetData(), sizeof(CommandUpiuData)), 0);

  // Check response
  ResponseUpiu response(response_or->GetData());
  EXPECT_EQ(response.GetHeader().trans_code(), UpiuTransactionCodes::kResponse);
  EXPECT_EQ(response.GetHeader().status, static_cast<uint8_t>(scsi::StatusCode::GOOD));
  EXPECT_EQ(response.GetHeader().response, UpiuHeaderResponseCode::kTargetSuccess);
}

TEST_F(RequestProcessorTest, SendScsiUpiuTimeout) {
  constexpr uint8_t kTestLun = 0;

  dut_->GetTransferRequestProcessor().DisableCompletion();
  dut_->GetTransferRequestProcessor().SetTimeout(zx::msec(100));

  // Send scsi command with SendScsiUpiu()
  uint8_t cdb_buffer[6] = {};
  auto cdb = reinterpret_cast<scsi::TestUnitReadyCDB *>(cdb_buffer);
  cdb->opcode = scsi::Opcode::TEST_UNIT_READY;

  ScsiCommandUpiu upiu(cdb_buffer, sizeof(*cdb), DataDirection::kNone);
  auto response_or = dut_->GetTransferRequestProcessor().SendAdminScsiCmd(upiu, kTestLun);
  ASSERT_EQ(response_or.status_value(), ZX_ERR_TIMED_OUT);
}

TEST_F(RequestProcessorTest, SendScsiUpiuWithAdminSlotIsFull) {
  constexpr uint8_t kTestLun = 0;

  ASSERT_OK(ReserveAdminSlot());

  uint8_t cdb_buffer[6] = {};
  auto cdb = reinterpret_cast<scsi::TestUnitReadyCDB *>(cdb_buffer);
  cdb->opcode = scsi::Opcode::TEST_UNIT_READY;

  ScsiCommandUpiu upiu(cdb_buffer, sizeof(*cdb), DataDirection::kNone);
  auto response = dut_->GetTransferRequestProcessor().SendAdminScsiCmd(upiu, kTestLun);
  ASSERT_EQ(response.status_value(), ZX_ERR_NO_RESOURCES);
}

TEST_F(RequestProcessorTest, SendScsiUpiuWithSlotIsFull) {
  const uint8_t kMaxSlotCount =
      dut_->GetTransferRequestProcessor().GetSlotCount() - kAdminCommandSlotCount;

  // Reserve all slots.
  for (uint8_t slot_num = 0; slot_num < kMaxSlotCount; ++slot_num) {
    ASSERT_OK(ReserveSlot<ufs::TransferRequestProcessor>());
  }

  auto slot = dut_->GetTransferRequestProcessor().ReserveSlot();
  ASSERT_EQ(slot.status_value(), ZX_ERR_NO_RESOURCES);
}

TEST_F(RequestProcessorTest, SendAdminScsiCmdWithSlotIsFull) {
  constexpr uint8_t kTestLun = 0;
  const uint8_t kMaxSlotCount =
      dut_->GetTransferRequestProcessor().GetSlotCount() - kAdminCommandSlotCount;

  // Reserve all I/O slots.
  for (uint8_t slot_num = 0; slot_num < kMaxSlotCount; ++slot_num) {
    ASSERT_OK(ReserveSlot<ufs::TransferRequestProcessor>());
  }

  uint8_t cdb_buffer[6] = {};
  auto cdb = reinterpret_cast<scsi::TestUnitReadyCDB *>(cdb_buffer);
  cdb->opcode = scsi::Opcode::TEST_UNIT_READY;

  ScsiCommandUpiu upiu(cdb_buffer, sizeof(*cdb), DataDirection::kNone);

  // Admin command should succeed even if all I/O slots are full.
  auto response = dut_->GetTransferRequestProcessor().SendAdminScsiCmd(upiu, kTestLun);
  ASSERT_OK(response);
}

TEST_F(RequestProcessorTest, BlockSlotAllocationGatesIoSlotsOnly) {
  constexpr uint8_t kTestLun = 0;
  ufs::TransferRequestProcessor &processor = dut_->GetTransferRequestProcessor();

  // With an I/O slot held the drain cannot complete...
  zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_OK(slot);
  ASSERT_EQ(processor.BlockSlotAllocation(zx::msec(10)).status_value(), ZX_ERR_TIMED_OUT);

  // ...but allocation is blocked regardless of the outcome.
  ASSERT_EQ(ReserveSlot<ufs::TransferRequestProcessor>().status_value(), ZX_ERR_BAD_STATE);

  // Admin UPIUs are not gated: the power sequence itself needs them.
  uint8_t cdb_buffer[6] = {};
  auto cdb = reinterpret_cast<scsi::TestUnitReadyCDB *>(cdb_buffer);
  cdb->opcode = scsi::Opcode::TEST_UNIT_READY;
  ScsiCommandUpiu upiu(cdb_buffer, sizeof(*cdb), DataDirection::kNone);
  ASSERT_OK(processor.SendAdminScsiCmd(upiu, kTestLun));

  // Once the held slot is released the drain completes.
  ASSERT_OK(ClearSlot(slot.value()));
  ASSERT_OK(processor.BlockSlotAllocation(zx::msec(10)));
  ASSERT_EQ(ReserveSlot<ufs::TransferRequestProcessor>().status_value(), ZX_ERR_BAD_STATE);

  processor.UnblockSlotAllocation();
  ASSERT_OK(ReserveSlot<ufs::TransferRequestProcessor>());
}

TEST_F(RequestProcessorTest, BlockSlotAllocationWaitsForHeldSlots) {
  ufs::TransferRequestProcessor &processor = dut_->GetTransferRequestProcessor();
  zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_OK(slot);

  // Release the slot from another thread while BlockSlotAllocation() is waiting for it, as the
  // I/O worker does when the in-flight command completes.
  std::thread releaser([&]() {
    zx::nanosleep(zx::deadline_after(zx::msec(50)));
    EXPECT_OK(ClearSlot(slot.value()));
  });
  EXPECT_OK(processor.BlockSlotAllocation(zx::sec(10)));
  releaser.join();
  EXPECT_EQ(processor.GetInflightIoCount(), 0u);
  processor.UnblockSlotAllocation();
}

TEST_F(RequestProcessorTest, BlockSlotAllocationReclaimsTimedOutSlots) {
  ufs::TransferRequestProcessor &processor = dut_->GetTransferRequestProcessor();

  // A request that timed out while the controller still owned its slot is normally reclaimed by
  // the next ReserveSlot() once the doorbell has cleared. The gate short-circuits ReserveSlot(),
  // so the drain has to reclaim such a slot itself instead of waiting for the full timeout.
  zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_OK(slot);
  SetSlotTimedOut(slot.value());
  ASSERT_EQ(GetSlotStateCount(SlotState::kTimeout), 1u);

  const zx::time start = zx::clock::get_monotonic();
  EXPECT_OK(processor.BlockSlotAllocation(zx::sec(10)));
  EXPECT_LT(zx::clock::get_monotonic() - start, zx::sec(5));
  EXPECT_EQ(GetSlotStateCount(SlotState::kTimeout), 0u);
  EXPECT_EQ(processor.GetInflightIoCount(), 0u);
  processor.UnblockSlotAllocation();
}

TEST_F(RequestProcessorTest, SendIoScsiCmdFailureCallsCallback) {
  constexpr uint8_t kTestLun = 0;
  zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_OK(slot);

  uint8_t cdb_buffer[6] = {};
  auto cdb = reinterpret_cast<scsi::TestUnitReadyCDB *>(cdb_buffer);
  cdb->opcode = scsi::Opcode::TEST_UNIT_READY;

  // Create a 4KB VMO, but specify an offset/length beyond its size so that pinning fails.
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));

  ScsiCommandUpiu upiu(cdb_buffer, sizeof(*cdb), DataDirection::kDeviceToHost,
                       zx_system_get_page_size());

  bool callback_called = false;
  zx_status_t callback_status = ZX_OK;
  dut_->GetTransferRequestProcessor().SendIoScsiCmd(
      upiu, kTestLun, slot.value(), vmo.borrow(), zx_system_get_page_size() * 2,
      zx_system_get_page_size(), [&](zx_status_t status) {
        callback_called = true;
        callback_status = status;
      });

  EXPECT_TRUE(callback_called);
  EXPECT_EQ(callback_status, ZX_ERR_OUT_OF_RANGE);

  // Verify that the slot was released on failure and can be reserved again.
  zx::result<uint8_t> new_slot = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_OK(new_slot);
  EXPECT_EQ(new_slot.value(), slot.value());
}

TEST_F(RequestProcessorTest, SendIoScsiCmdInvalidVmoCallsCallback) {
  constexpr uint8_t kTestLun = 0;
  zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_OK(slot);

  uint8_t cdb_buffer[6] = {};
  auto cdb = reinterpret_cast<scsi::TestUnitReadyCDB *>(cdb_buffer);
  cdb->opcode = scsi::Opcode::TEST_UNIT_READY;

  // With transfer bytes > 0 but invalid VMO, SendIoScsiCmd should fail and invoke the callback with
  // ZX_ERR_BAD_HANDLE.
  ScsiCommandUpiu upiu(cdb_buffer, sizeof(*cdb), DataDirection::kDeviceToHost, 1024);

  bool callback_called = false;
  zx_status_t callback_status = ZX_OK;
  dut_->GetTransferRequestProcessor().SendIoScsiCmd(upiu, kTestLun, slot.value(), zx::unowned_vmo(),
                                                    0, 1024, [&](zx_status_t status) {
                                                      callback_called = true;
                                                      callback_status = status;
                                                    });

  EXPECT_TRUE(callback_called);
  EXPECT_EQ(callback_status, ZX_ERR_BAD_HANDLE);

  // Verify that the slot was released on failure and can be reserved again.
  zx::result<uint8_t> new_slot = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_OK(new_slot);
  EXPECT_EQ(new_slot.value(), slot.value());
}

TEST_F(RequestProcessorTest, ZeroLengthWithValidVmo) {
  constexpr uint8_t kTestLun = 0;
  zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_OK(slot);

  uint8_t cdb_buffer[6] = {};
  auto cdb = reinterpret_cast<scsi::TestUnitReadyCDB *>(cdb_buffer);
  cdb->opcode = scsi::Opcode::TEST_UNIT_READY;

  ScsiCommandUpiu upiu(cdb_buffer, sizeof(*cdb), DataDirection::kDeviceToHost, 0);

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));

  libsync::Completion done;
  zx_status_t callback_status = ZX_ERR_INTERNAL;
  dut_->GetTransferRequestProcessor().SendIoScsiCmd(upiu, kTestLun, slot.value(), vmo.borrow(), 0,
                                                    0, [&](zx_status_t status) {
                                                      callback_status = status;
                                                      done.Signal();
                                                    });

  done.Wait();
  EXPECT_OK(callback_status);
}

TEST_F(RequestProcessorTest, SyncRequestPanicsOnAdminWorkerDispatcher) {
  ASSERT_DEATH(
      {
        libsync::Completion done;
        async::PostTask(dut_->admin_worker_dispatcher()->async_dispatcher(), [&]() {
          uint8_t cdb_buffer[6] = {};
          auto cdb = reinterpret_cast<scsi::TestUnitReadyCDB *>(cdb_buffer);
          cdb->opcode = scsi::Opcode::TEST_UNIT_READY;
          ScsiCommandUpiu upiu(cdb_buffer, sizeof(*cdb), DataDirection::kNone);
          [[maybe_unused]] auto result =
              dut_->GetTransferRequestProcessor().SendAdminScsiCmd(upiu, 0);
          done.Signal();
        });
        done.Wait();
      },
      "Synchronous UFS request cannot be issued from inside IO or Admin worker dispatcher thread!");
}

TEST_F(RequestProcessorTest, SyncRequestPanicsOnIoWorkerDispatcher) {
  ASSERT_DEATH(
      {
        libsync::Completion done;
        async::PostTask(dut_->io_worker_dispatcher()->async_dispatcher(), [&]() {
          uint8_t cdb_buffer[6] = {};
          auto cdb = reinterpret_cast<scsi::TestUnitReadyCDB *>(cdb_buffer);
          cdb->opcode = scsi::Opcode::TEST_UNIT_READY;
          ScsiCommandUpiu upiu(cdb_buffer, sizeof(*cdb), DataDirection::kNone);
          [[maybe_unused]] auto result =
              dut_->GetTransferRequestProcessor().SendAdminScsiCmd(upiu, 0);
          done.Signal();
        });
        done.Wait();
      },
      "Synchronous UFS request cannot be issued from inside IO or Admin worker dispatcher thread!");
}

TEST_F(RequestProcessorTest, PreparePrdtPanicsOnInsufficientPhysicalAddresses) {
  constexpr uint8_t kTestLun = 0;
  zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
  ASSERT_OK(slot);

  uint8_t cdb_buffer[6] = {};
  auto *cdb = reinterpret_cast<scsi::TestUnitReadyCDB *>(cdb_buffer);
  cdb->opcode = scsi::Opcode::TEST_UNIT_READY;

  // A transfer spanning two pages requires 2 PRDT entries, while only 1 physical address is
  // supplied.
  const uint32_t transfer_bytes = zx_system_get_page_size() + 512;
  ScsiCommandUpiu upiu(cdb_buffer, sizeof(*cdb), DataDirection::kDeviceToHost, transfer_bytes);
  const std::array<zx_paddr_t, 1> buffer_phys = {0x1000};

  ASSERT_DEATH(
      {
        ufs::TransferRequestProcessor &processor = dut_->GetTransferRequestProcessor();
        std::scoped_lock lock(processor.GetSlotLock());
        processor.PreparePrdt<ScsiCommandUpiu>(upiu, kTestLun, slot.value(), buffer_phys,
                                               upiu.GetResponseOffset(), upiu.GetResponseLength());
      },
      "Insufficient physical addresses");

  ASSERT_OK(ClearSlot(slot.value()));
}

TEST_F(RequestProcessorTest, CommandUpiuGetDataDirection) {
  CommandUpiu default_cmd;
  EXPECT_EQ(default_cmd.GetDataDirection(), DataDirection::kNone);

  CommandUpiu none_cmd(UpiuCommandSetType::kScsi, DataDirection::kNone);
  EXPECT_EQ(none_cmd.GetDataDirection(), DataDirection::kNone);

  CommandUpiu read_cmd(UpiuCommandSetType::kScsi, DataDirection::kDeviceToHost);
  EXPECT_EQ(read_cmd.GetDataDirection(), DataDirection::kDeviceToHost);

  CommandUpiu write_cmd(UpiuCommandSetType::kScsi, DataDirection::kHostToDevice);
  EXPECT_EQ(write_cmd.GetDataDirection(), DataDirection::kHostToDevice);

  // Verify copy-from-raw-data constructor and virtual dispatch through AbstractRequestUpiu.
  CommandUpiu copied_read(*read_cmd.GetData<CommandUpiuData>());
  const AbstractRequestUpiu<CommandUpiuData, ResponseUpiuData> &read_base = copied_read;
  EXPECT_EQ(read_base.GetDataDirection(), DataDirection::kDeviceToHost);

  CommandUpiu copied_write(*write_cmd.GetData<CommandUpiuData>());
  const AbstractRequestUpiu<CommandUpiuData, ResponseUpiuData> &write_base = copied_write;
  EXPECT_EQ(write_base.GetDataDirection(), DataDirection::kHostToDevice);

  CommandUpiu copied_none(*none_cmd.GetData<CommandUpiuData>());
  const AbstractRequestUpiu<CommandUpiuData, ResponseUpiuData> &none_base = copied_none;
  EXPECT_EQ(none_base.GetDataDirection(), DataDirection::kNone);

  // Verify ScsiCommandUpiu inherits CommandUpiu::GetDataDirection().
  scsi::Read10CDB read_cdb = {};
  read_cdb.opcode = scsi::Opcode::READ_10;
  ScsiCommandUpiu scsi_read(reinterpret_cast<const uint8_t *>(&read_cdb), sizeof(read_cdb),
                            DataDirection::kDeviceToHost, kMockBlockSize);
  EXPECT_EQ(scsi_read.GetDataDirection(), DataDirection::kDeviceToHost);

  scsi::Write10CDB write_cdb = {};
  write_cdb.opcode = scsi::Opcode::WRITE_10;
  ScsiCommandUpiu scsi_write(reinterpret_cast<const uint8_t *>(&write_cdb), sizeof(write_cdb),
                             DataDirection::kHostToDevice, kMockBlockSize);
  EXPECT_EQ(scsi_write.GetDataDirection(), DataDirection::kHostToDevice);

  scsi::TestUnitReadyCDB tur_cdb = {};
  tur_cdb.opcode = scsi::Opcode::TEST_UNIT_READY;
  ScsiCommandUpiu scsi_none(reinterpret_cast<const uint8_t *>(&tur_cdb), sizeof(tur_cdb),
                            DataDirection::kNone);
  EXPECT_EQ(scsi_none.GetDataDirection(), DataDirection::kNone);

  // Non-command request UPIUs have no PRDT data phase and must remain kNone.
  ReadAttributeUpiu query_upiu(Attributes::bBootLunEn);
  EXPECT_EQ(query_upiu.GetDataDirection(), DataDirection::kNone);

  NopOutUpiu nop_upiu;
  EXPECT_EQ(nop_upiu.GetDataDirection(), DataDirection::kNone);
}

TEST_F(RequestProcessorTest, SendIoScsiCmdSetsDirectionSlotUtrdAndPostDmaInvalidation) {
  constexpr uint8_t kTestLun = 0;

  struct WaitState {
    libsync::Completion done;
    zx_status_t status = ZX_ERR_INTERNAL;
  };

  InterruptEnableReg::Get()
      .ReadFrom(mock_device_.GetRegisters())
      .set_utp_transfer_request_completion_enable(false)
      .WriteTo(mock_device_.GetRegisters());
  auto cleanup = fit::defer([this] {
    dut_->GetTransferRequestProcessor().EnableCompletion();
    InterruptEnableReg::Get()
        .ReadFrom(mock_device_.GetRegisters())
        .set_utp_transfer_request_completion_enable(true)
        .WriteTo(mock_device_.GetRegisters());
  });

  zx::vmo data_vmo;
  ASSERT_OK(zx::vmo::create(kMockBlockSize, 0, &data_vmo));
  // ZX_VMO_OP_CACHE_CLEAN_INVALIDATE requires ZX_RIGHT_READ; swapping this VMO into the slot
  // before RequestCompletion() lets us verify whether post-DMA cache invalidation actually runs.
  zx::vmo no_read_vmo;
  ASSERT_OK(data_vmo.duplicate(ZX_DEFAULT_VMO_RIGHTS & ~ZX_RIGHT_READ, &no_read_vmo));

  // 1. SCSI READ(10): is_read == true, UTRD DD == kDeviceToHost, post-DMA cache invalidation runs
  // in RequestCompletion().
  {
    dut_->GetTransferRequestProcessor().DisableCompletion();
    zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
    ASSERT_OK(slot);

    scsi::Read10CDB cdb = {};
    cdb.opcode = scsi::Opcode::READ_10;
    cdb.transfer_length = htobe16(1);
    ScsiCommandUpiu upiu(reinterpret_cast<const uint8_t *>(&cdb), sizeof(cdb),
                         DataDirection::kDeviceToHost, kMockBlockSize);

    auto wait_state = std::make_shared<WaitState>();
    dut_->GetTransferRequestProcessor().SendIoScsiCmd(upiu, kTestLun, slot.value(),
                                                      data_vmo.borrow(), 0, kMockBlockSize,
                                                      [wait_state](zx_status_t status) {
                                                        wait_state->status = status;
                                                        wait_state->done.Signal();
                                                      });

    {
      std::scoped_lock lock(dut_->GetTransferRequestProcessor().GetSlotLock());
      RequestSlot &request_slot =
          dut_->GetTransferRequestProcessor().GetRequestListLocked().GetSlot(slot.value());
      ASSERT_EQ(request_slot.state, SlotState::kScheduled);
      EXPECT_TRUE(request_slot.is_read);
      auto *descriptor = dut_->GetTransferRequestProcessor()
                             .GetRequestListLocked()
                             .GetRequestDescriptor<TransferRequestDescriptor>(slot.value());
      EXPECT_EQ(descriptor->data_direction(), DataDirection::kDeviceToHost);
      request_slot.data_vmo = no_read_vmo.borrow();
    }

    dut_->GetTransferRequestProcessor().EnableCompletion();
    ASSERT_EQ(dut_->GetTransferRequestProcessor().ProcessCompletionOfIoRequests(), 1u);
    wait_state->done.Wait();
    EXPECT_EQ(wait_state->status, ZX_ERR_ACCESS_DENIED);
  }

  // 2. SCSI WRITE(10): is_read == false, UTRD DD == kHostToDevice, post-DMA cache invalidation is
  // skipped in RequestCompletion().
  {
    dut_->GetTransferRequestProcessor().DisableCompletion();
    zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
    ASSERT_OK(slot);

    scsi::Write10CDB cdb = {};
    cdb.opcode = scsi::Opcode::WRITE_10;
    cdb.transfer_length = htobe16(1);
    ScsiCommandUpiu upiu(reinterpret_cast<const uint8_t *>(&cdb), sizeof(cdb),
                         DataDirection::kHostToDevice, kMockBlockSize);

    auto wait_state = std::make_shared<WaitState>();
    dut_->GetTransferRequestProcessor().SendIoScsiCmd(upiu, kTestLun, slot.value(),
                                                      data_vmo.borrow(), 0, kMockBlockSize,
                                                      [wait_state](zx_status_t status) {
                                                        wait_state->status = status;
                                                        wait_state->done.Signal();
                                                      });

    {
      std::scoped_lock lock(dut_->GetTransferRequestProcessor().GetSlotLock());
      RequestSlot &request_slot =
          dut_->GetTransferRequestProcessor().GetRequestListLocked().GetSlot(slot.value());
      ASSERT_EQ(request_slot.state, SlotState::kScheduled);
      EXPECT_FALSE(request_slot.is_read);
      auto *descriptor = dut_->GetTransferRequestProcessor()
                             .GetRequestListLocked()
                             .GetRequestDescriptor<TransferRequestDescriptor>(slot.value());
      EXPECT_EQ(descriptor->data_direction(), DataDirection::kHostToDevice);
      request_slot.data_vmo = no_read_vmo.borrow();
    }

    dut_->GetTransferRequestProcessor().EnableCompletion();
    ASSERT_EQ(dut_->GetTransferRequestProcessor().ProcessCompletionOfIoRequests(), 1u);
    wait_state->done.Wait();
    EXPECT_OK(wait_state->status);
  }

  // 3. No-data SCSI command (TEST UNIT READY): is_read == false, UTRD DD == kNone.
  {
    dut_->GetTransferRequestProcessor().DisableCompletion();
    zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
    ASSERT_OK(slot);

    scsi::TestUnitReadyCDB cdb = {};
    cdb.opcode = scsi::Opcode::TEST_UNIT_READY;
    ScsiCommandUpiu upiu(reinterpret_cast<const uint8_t *>(&cdb), sizeof(cdb),
                         DataDirection::kNone);

    auto wait_state = std::make_shared<WaitState>();
    dut_->GetTransferRequestProcessor().SendIoScsiCmd(
        upiu, kTestLun, slot.value(), zx::unowned_vmo(), 0, 0, [wait_state](zx_status_t status) {
          wait_state->status = status;
          wait_state->done.Signal();
        });

    {
      std::scoped_lock lock(dut_->GetTransferRequestProcessor().GetSlotLock());
      RequestSlot &request_slot =
          dut_->GetTransferRequestProcessor().GetRequestListLocked().GetSlot(slot.value());
      ASSERT_EQ(request_slot.state, SlotState::kScheduled);
      EXPECT_FALSE(request_slot.is_read);
      auto *descriptor = dut_->GetTransferRequestProcessor()
                             .GetRequestListLocked()
                             .GetRequestDescriptor<TransferRequestDescriptor>(slot.value());
      EXPECT_EQ(descriptor->data_direction(), DataDirection::kNone);
    }

    dut_->GetTransferRequestProcessor().EnableCompletion();
    ASSERT_EQ(dut_->GetTransferRequestProcessor().ProcessCompletionOfIoRequests(), 1u);
    wait_state->done.Wait();
    EXPECT_OK(wait_state->status);
  }
}

TEST_F(RequestProcessorTest, SendIoScsiCmdEnforcesBtiPinPermissionsByDirection) {
  constexpr uint8_t kTestLun = 0;

  struct WaitState {
    libsync::Completion done;
    zx_status_t status = ZX_ERR_INTERNAL;
  };

  std::atomic<uint32_t> read_calls{0};
  std::atomic<uint32_t> write_calls{0};
  mock_device_.GetScsiCommandProcessor().SetHook(
      scsi::Opcode::READ_10,
      [&](UfsMockDevice &mock_device, CommandUpiuData &command_upiu,
          ResponseUpiuData &response_upiu,
          cpp20::span<PhysicalRegionDescriptionTableEntry> &prdt_upius)
          -> zx::result<std::vector<uint8_t>> {
        read_calls.fetch_add(1);
        return zx::ok(std::vector<uint8_t>(kMockBlockSize, 0));
      });
  mock_device_.GetScsiCommandProcessor().SetHook(
      scsi::Opcode::WRITE_10,
      [&](UfsMockDevice &mock_device, CommandUpiuData &command_upiu,
          ResponseUpiuData &response_upiu,
          cpp20::span<PhysicalRegionDescriptionTableEntry> &prdt_upius)
          -> zx::result<std::vector<uint8_t>> {
        write_calls.fetch_add(1);
        return zx::ok(std::vector<uint8_t>{});
      });
  auto cleanup = fit::defer([this] { mock_device_.GetScsiCommandProcessor().Reset(); });

  zx::vmo base_vmo;
  ASSERT_OK(zx::vmo::create(kMockBlockSize, 0, &base_vmo));
  zx::vmo ro_vmo;
  ASSERT_OK(base_vmo.duplicate(ZX_DEFAULT_VMO_RIGHTS & ~ZX_RIGHT_WRITE, &ro_vmo));
  zx::vmo wo_vmo;
  ASSERT_OK(base_vmo.duplicate(ZX_DEFAULT_VMO_RIGHTS & ~ZX_RIGHT_READ, &wo_vmo));

  // READ pins with ZX_BTI_PERM_WRITE, so a read-only VMO must fail at BTI pin before DMA/doorbell.
  {
    zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
    ASSERT_OK(slot);

    scsi::Read10CDB cdb = {};
    cdb.opcode = scsi::Opcode::READ_10;
    cdb.transfer_length = htobe16(1);
    ScsiCommandUpiu upiu(reinterpret_cast<const uint8_t *>(&cdb), sizeof(cdb),
                         DataDirection::kDeviceToHost, kMockBlockSize);

    auto wait_state = std::make_shared<WaitState>();
    dut_->GetTransferRequestProcessor().SendIoScsiCmd(upiu, kTestLun, slot.value(), ro_vmo.borrow(),
                                                      0, kMockBlockSize,
                                                      [wait_state](zx_status_t status) {
                                                        wait_state->status = status;
                                                        wait_state->done.Signal();
                                                      });
    wait_state->done.Wait();
    EXPECT_EQ(wait_state->status, ZX_ERR_ACCESS_DENIED);
    EXPECT_EQ(read_calls.load(), 0u);
  }

  // WRITE pins with ZX_BTI_PERM_READ, so a write-only VMO must fail at BTI pin before DMA/doorbell.
  {
    zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
    ASSERT_OK(slot);

    scsi::Write10CDB cdb = {};
    cdb.opcode = scsi::Opcode::WRITE_10;
    cdb.transfer_length = htobe16(1);
    ScsiCommandUpiu upiu(reinterpret_cast<const uint8_t *>(&cdb), sizeof(cdb),
                         DataDirection::kHostToDevice, kMockBlockSize);

    auto wait_state = std::make_shared<WaitState>();
    dut_->GetTransferRequestProcessor().SendIoScsiCmd(upiu, kTestLun, slot.value(), wo_vmo.borrow(),
                                                      0, kMockBlockSize,
                                                      [wait_state](zx_status_t status) {
                                                        wait_state->status = status;
                                                        wait_state->done.Signal();
                                                      });
    wait_state->done.Wait();
    EXPECT_EQ(wait_state->status, ZX_ERR_ACCESS_DENIED);
    EXPECT_EQ(write_calls.load(), 0u);
  }

  // WRITE pins with ZX_BTI_PERM_READ (not ZX_BTI_PERM_WRITE), so a read-only VMO succeeds.
  {
    zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
    ASSERT_OK(slot);

    scsi::Write10CDB cdb = {};
    cdb.opcode = scsi::Opcode::WRITE_10;
    cdb.transfer_length = htobe16(1);
    ScsiCommandUpiu upiu(reinterpret_cast<const uint8_t *>(&cdb), sizeof(cdb),
                         DataDirection::kHostToDevice, kMockBlockSize);

    auto wait_state = std::make_shared<WaitState>();
    dut_->GetTransferRequestProcessor().SendIoScsiCmd(upiu, kTestLun, slot.value(), ro_vmo.borrow(),
                                                      0, kMockBlockSize,
                                                      [wait_state](zx_status_t status) {
                                                        wait_state->status = status;
                                                        wait_state->done.Signal();
                                                      });
    wait_state->done.Wait();
    EXPECT_OK(wait_state->status);
    EXPECT_EQ(write_calls.load(), 1u);
  }
}

TEST_F(RequestProcessorTest, RpmbCommandsSetUtrdDataDirection) {
  constexpr uint8_t kRpmbLun = std::to_underlying(WellKnownLuns::kRpmb);
  constexpr uint32_t kFrameSize = 512;
  constexpr uint32_t kUtrdReservedBit27 = 1u << 27u;

  struct WaitState {
    libsync::Completion done;
    zx_status_t status = ZX_ERR_INTERNAL;
  };

  InterruptEnableReg::Get()
      .ReadFrom(mock_device_.GetRegisters())
      .set_utp_transfer_request_completion_enable(false)
      .WriteTo(mock_device_.GetRegisters());
  auto cleanup = fit::defer([this] {
    dut_->GetTransferRequestProcessor().EnableCompletion();
    InterruptEnableReg::Get()
        .ReadFrom(mock_device_.GetRegisters())
        .set_utp_transfer_request_completion_enable(true)
        .WriteTo(mock_device_.GetRegisters());
  });

  zx::vmo data_vmo;
  ASSERT_OK(zx::vmo::create(kMockBlockSize, 0, &data_vmo));

  // SECURITY PROTOCOL OUT (HostToDevice) to RPMB LUN sets UTRD DD = kHostToDevice and leaves
  // reserved bit 27 cleared (UFSHCI 3.0/4.0 section 6.1.1).
  {
    dut_->GetTransferRequestProcessor().DisableCompletion();
    zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
    ASSERT_OK(slot);

    scsi::SecurityProtocolOutCDB cdb = {};
    cdb.opcode = scsi::Opcode::SECURITY_PROTOCOL_OUT;
    cdb.security_protocol = 0xEC;
    cdb.security_protocol_specific = htobe16(0x0001);
    cdb.set_inc_512(false);
    cdb.transfer_length = htobe32(kFrameSize);
    ScsiCommandUpiu upiu(reinterpret_cast<const uint8_t *>(&cdb), sizeof(cdb),
                         DataDirection::kHostToDevice, kFrameSize);

    auto wait_state = std::make_shared<WaitState>();
    dut_->GetTransferRequestProcessor().SendIoScsiCmd(upiu, kRpmbLun, slot.value(),
                                                      data_vmo.borrow(), 0, kMockBlockSize,
                                                      [wait_state](zx_status_t status) {
                                                        wait_state->status = status;
                                                        wait_state->done.Signal();
                                                      });

    {
      std::scoped_lock lock(dut_->GetTransferRequestProcessor().GetSlotLock());
      const RequestSlot &request_slot =
          dut_->GetTransferRequestProcessor().GetRequestListLocked().GetSlot(slot.value());
      ASSERT_EQ(request_slot.state, SlotState::kScheduled);
      EXPECT_FALSE(request_slot.is_read);
      auto *descriptor = dut_->GetTransferRequestProcessor()
                             .GetRequestListLocked()
                             .GetRequestDescriptor<TransferRequestDescriptor>(slot.value());
      EXPECT_EQ(descriptor->data_direction(), DataDirection::kHostToDevice);
      EXPECT_EQ(descriptor->dwords[0] & kUtrdReservedBit27, 0u);
    }

    dut_->GetTransferRequestProcessor().EnableCompletion();
    ASSERT_EQ(dut_->GetTransferRequestProcessor().ProcessCompletionOfIoRequests(), 1u);
    wait_state->done.Wait();
    EXPECT_OK(wait_state->status);
  }

  // SECURITY PROTOCOL IN (DeviceToHost) to RPMB LUN sets UTRD DD = kDeviceToHost and leaves
  // reserved bit 27 cleared.
  {
    dut_->GetTransferRequestProcessor().DisableCompletion();
    zx::result<uint8_t> slot = ReserveSlot<ufs::TransferRequestProcessor>();
    ASSERT_OK(slot);

    scsi::SecurityProtocolInCDB cdb = {};
    cdb.opcode = scsi::Opcode::SECURITY_PROTOCOL_IN;
    cdb.security_protocol = 0xEC;
    cdb.security_protocol_specific = htobe16(0x0001);
    cdb.set_inc_512(false);
    cdb.allocation_length = htobe32(kFrameSize);
    ScsiCommandUpiu upiu(reinterpret_cast<const uint8_t *>(&cdb), sizeof(cdb),
                         DataDirection::kDeviceToHost, kFrameSize);

    auto wait_state = std::make_shared<WaitState>();
    dut_->GetTransferRequestProcessor().SendIoScsiCmd(upiu, kRpmbLun, slot.value(),
                                                      data_vmo.borrow(), 0, kMockBlockSize,
                                                      [wait_state](zx_status_t status) {
                                                        wait_state->status = status;
                                                        wait_state->done.Signal();
                                                      });

    {
      std::scoped_lock lock(dut_->GetTransferRequestProcessor().GetSlotLock());
      const RequestSlot &request_slot =
          dut_->GetTransferRequestProcessor().GetRequestListLocked().GetSlot(slot.value());
      ASSERT_EQ(request_slot.state, SlotState::kScheduled);
      EXPECT_TRUE(request_slot.is_read);
      auto *descriptor = dut_->GetTransferRequestProcessor()
                             .GetRequestListLocked()
                             .GetRequestDescriptor<TransferRequestDescriptor>(slot.value());
      EXPECT_EQ(descriptor->data_direction(), DataDirection::kDeviceToHost);
      EXPECT_EQ(descriptor->dwords[0] & kUtrdReservedBit27, 0u);
    }

    dut_->GetTransferRequestProcessor().EnableCompletion();
    ASSERT_EQ(dut_->GetTransferRequestProcessor().ProcessCompletionOfIoRequests(), 1u);
    wait_state->done.Wait();
    EXPECT_OK(wait_state->status);
  }
}

}  // namespace ufs
