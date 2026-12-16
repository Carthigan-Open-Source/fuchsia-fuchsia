// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/block/drivers/ufs/device_manager.h"

#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/trace/event.h>
#include <lib/zx/clock.h>
#include <zircon/assert.h>

#include <algorithm>
#include <format>
#include <string>
#include <utility>

#include <safemath/safe_math.h>

#include "src/devices/block/drivers/ufs/registers.h"
#include "src/devices/block/drivers/ufs/transfer_request_processor.h"
#include "src/devices/block/drivers/ufs/ufs.h"
#include "src/devices/block/drivers/ufs/upiu/upiu_transactions.h"
#include "transfer_request_processor.h"

namespace ufs {
namespace {

std::string FormatMibResult(const zx::result<uint32_t> &result, bool hex = false) {
  if (result.is_error()) {
    return result.status_string();
  }
  return hex ? std::format("0x{:02x}", result.value()) : std::format("{}", result.value());
}

}  // namespace

zx::result<std::unique_ptr<DeviceManager>> DeviceManager::Create(
    Ufs &controller, TransferRequestProcessor &transfer_request_processor,
    InspectProperties &properties) {
  fbl::AllocChecker ac;
  auto device_manager = fbl::make_unique_checked<DeviceManager>(
      &ac, controller, transfer_request_processor, properties);
  if (!ac.check()) {
    fdf::error("Failed to allocate device manager.");
    return zx::error(ZX_ERR_NO_MEMORY);
  }
  return zx::ok(std::move(device_manager));
}

zx::result<> DeviceManager::SendLinkStartUp() {
  if (zx::result<> result = controller_.Notify(NotifyEvent::kPreLinkStartup, 0);
      result.is_error()) {
    fdf::error("PreLinkStartup callback failed: {}", result);
    return result.take_error();
  }

  constexpr size_t kMaxLinkStartUpAttempts = 3;
  for (size_t attempt = 1; attempt <= kMaxLinkStartUpAttempts; ++attempt) {
    DmeLinkStartUpUicCommand link_startup_command(controller_);
    auto result = link_startup_command.SendCommand();
    if (result.is_ok()) {
      {
        std::lock_guard<std::mutex> lock(power_lock_);
        current_link_state_ = LinkState::kActive;
      }
      // Delivered here rather than from the UIC command's post-processing so that the callback
      // runs with uic_lock() released and may itself issue DME commands.
      return controller_.Notify(NotifyEvent::kPostLinkStartup, 0);
    }
    fdf::warn("UFS link startup attempt {}/{} failed: {}", attempt, kMaxLinkStartUpAttempts,
              result.status_string());
    if (attempt < kMaxLinkStartUpAttempts) {
      zx::nanosleep(zx::deadline_after(zx::msec(10)));
    }
  }

  fdf::error("Failed to startup UFS link after {} attempts", kMaxLinkStartUpAttempts);
  return zx::error(ZX_ERR_INTERNAL);
}

zx::result<> DeviceManager::DeviceInit() {
  zx::time device_init_start_time = zx::clock::get_monotonic();
  if (zx::result<> result = SetFlag(Flags::fDeviceInit); result.is_error()) {
    return result.take_error();
  }

  zx::time device_init_time_out = device_init_start_time + zx::usec(kDeviceInitTimeoutUs);
  while (true) {
    zx::result<uint8_t> flag = ReadFlag(Flags::fDeviceInit);
    if (flag.is_error()) {
      return flag.take_error();
    }

    if (!flag.value())
      break;

    if (zx::clock::get_monotonic() > device_init_time_out) {
      fdf::error("Wait for fDeviceInit timed out");
      return zx::error(ZX_ERR_TIMED_OUT);
    }
    zx::nanosleep(zx::deadline_after(kDeviceInitPollInterval));
  }
  return zx::ok();
}

ExtendedUfsFeaturesSupport DeviceManager::GetExtendedUfsFeaturesSupport() const {
  // Copy to host byte order because DeviceDescriptor is packed and big-endian on the wire.
  return ExtendedUfsFeaturesSupport{betoh32(device_descriptor_.dExtendedUfsFeaturesSupport)};
}

zx::result<> DeviceManager::GetControllerDescriptor(inspect::Node &controller_node) {
  auto device_descriptor = ReadDescriptor<DeviceDescriptor>(DescriptorType::kDevice);
  if (device_descriptor.is_error()) {
    return device_descriptor.take_error();
  }
  device_descriptor_ = device_descriptor.value();

  // The field definitions for VersionReg and wSpecVersion are the same.
  // wSpecVersion use big-endian byte ordering.
  auto version = VersionReg::Get().FromValue(betoh16(device_descriptor_.wSpecVersion));
  fdf::info("UFS device version {}.{}{}", version.major_version_number(),
            version.minor_version_number(), version.version_suffix());

  fdf::info("{} enabled LUNs found", device_descriptor_.bNumberLU);

  // UFS 4.0 (JESD220F) section 14.1.4.2, Table 14.4; UFS 4.1 (JESD220G) section 14.1.5.2,
  // Table 14.4. Query BARRIER command support (sections 11.3.29 and 13.4.19) for Inspect only;
  // do not advertise BARRIER_SUPPORT to the block layer or issue BARRIER commands.
  const bool is_barrier_supported = GetExtendedUfsFeaturesSupport().barrier_support();
  properties_.barrier_supported =
      controller_node.CreateBool("barrier_supported", is_barrier_supported);
  fdf::info("UFS BARRIER command {}", is_barrier_supported ? "supported" : "not supported");

  auto geometry_descriptor = ReadDescriptor<GeometryDescriptor>(DescriptorType::kGeometry);
  if (geometry_descriptor.is_error()) {
    return geometry_descriptor.take_error();
  }
  geometry_descriptor_ = geometry_descriptor.value();

  // TODO(https://fxbug.dev/42075643): We need to functionalize the code to get max_lun_count_.
  if (geometry_descriptor_.bMaxNumberLU == 0) {
    max_lun_count_ = 8;
  } else if (geometry_descriptor_.bMaxNumberLU == 1) {
    max_lun_count_ = 32;
  } else {
    fdf::error("Invalid Geometry Descriptor bMaxNumberLU value={}",
               geometry_descriptor_.bMaxNumberLU);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  // The kDeviceDensityUnit is defined in the spec as 512.
  // qTotalRawDeviceCapacity use big-endian byte ordering.
  constexpr uint32_t kDeviceDensityUnit = 512;
  fdf::info("UFS device total size is {} bytes",
            betoh64(geometry_descriptor_.qTotalRawDeviceCapacity) * kDeviceDensityUnit);

  return zx::ok();
}

zx::result<uint32_t> DeviceManager::ReadAttribute(Attributes attribute, uint8_t index) {
  ReadAttributeUpiu read_attribute_upiu(attribute, index);
  auto query_response = req_processor_.SendQueryRequestUpiu(read_attribute_upiu);
  if (query_response.is_error()) {
    return query_response.take_error();
  }
  return zx::ok(query_response->GetResponse<AttributeResponseUpiu>().GetAttribute());
}

zx::result<> DeviceManager::WriteAttribute(Attributes attribute, uint32_t value, uint8_t index) {
  WriteAttributeUpiu write_attribute_upiu(attribute, value, index);
  auto query_response = req_processor_.SendQueryRequestUpiu(write_attribute_upiu);
  if (query_response.is_error()) {
    return query_response.take_error();
  }
  return zx::ok();
}

template <typename DescriptorReturnType>
zx::result<DescriptorReturnType> DeviceManager::ReadDescriptor(DescriptorType descriptor,
                                                               uint8_t index) {
  ReadDescriptorUpiu read_descriptor_upiu(descriptor, index, sizeof(DescriptorReturnType));
  auto query_response = req_processor_.SendQueryRequestUpiu(read_descriptor_upiu);
  if (query_response.is_error()) {
    return query_response.take_error();
  }
  DescriptorReturnType data;
  CustomMemCpy(
      &data,
      &query_response->GetResponse<DescriptorResponseUpiu>().GetDescriptor<DescriptorReturnType>(),
      sizeof(data));
  return zx::ok(data);
}

zx::result<uint8_t> DeviceManager::ReadFlag(Flags type) {
  ReadFlagUpiu read_flag_upiu(type);
  auto query_response = req_processor_.SendQueryRequestUpiu(read_flag_upiu);
  if (query_response.is_error()) {
    return query_response.take_error();
  }
  return zx::ok(query_response->GetResponse<FlagResponseUpiu>().GetFlag());
}

zx::result<> DeviceManager::SetFlag(Flags type) {
  SetFlagUpiu set_flag_upiu(type);
  auto query_response = req_processor_.SendQueryRequestUpiu(set_flag_upiu);
  if (query_response.is_error()) {
    return query_response.take_error();
  }
  return zx::ok();
}

zx::result<> DeviceManager::ClearFlag(Flags type) {
  ClearFlagUpiu claer_flag_upiu(type);
  auto query_response = req_processor_.SendQueryRequestUpiu(claer_flag_upiu);
  if (query_response.is_error()) {
    return query_response.take_error();
  }
  return zx::ok();
}

zx::result<uint32_t> DeviceManager::DmeGet(uint16_t mib_attribute) {
  DmeGetUicCommand dme_get_command(controller_, mib_attribute, 0);
  auto value = dme_get_command.SendCommand();
  if (value.is_error()) {
    return value.take_error();
  }
  if (!value.value().has_value()) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  return zx::ok(value.value().value());
}

zx::result<uint32_t> DeviceManager::DmePeerGet(uint16_t mib_attribute) {
  DmePeerGetUicCommand dme_peer_get_command(controller_, mib_attribute, 0);
  auto value = dme_peer_get_command.SendCommand();
  if (value.is_error()) {
    return value.take_error();
  }
  if (!value.value().has_value()) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  return zx::ok(value.value().value());
}

zx::result<> DeviceManager::DmeSet(uint16_t mib_attribute, uint32_t value) {
  DmeSetUicCommand dme_set_command(controller_, mib_attribute, 0, AttrSetType::kVolatile, value);
  if (auto result = dme_set_command.SendCommand(); result.is_error()) {
    return result.take_error();
  }
  return zx::ok();
}

zx::result<> DeviceManager::DmePeerSet(uint16_t mib_attribute, uint32_t value) {
  DmePeerSetUicCommand dme_peer_set_command(controller_, mib_attribute, 0, AttrSetType::kVolatile,
                                            value);
  if (auto result = dme_peer_set_command.SendCommand(); result.is_error()) {
    return result.take_error();
  }
  return zx::ok();
}

zx::result<uint32_t> DeviceManager::GetBootLunEnabled() {
  // Read bBootLunEn to confirm device interface is ok.
  zx::result<uint32_t> boot_lun_enabled = ReadAttribute(Attributes::bBootLunEn);
  if (boot_lun_enabled.is_error()) {
    return boot_lun_enabled.take_error();
  }
  fdf::debug("bBootLunEn 0x{:x}", boot_lun_enabled.value());
  return zx::ok(boot_lun_enabled.value());
}

zx::result<UnitDescriptor> DeviceManager::ReadUnitDescriptor(uint8_t lun) {
  return ReadDescriptor<UnitDescriptor>(DescriptorType::kUnit, lun);
}

zx::result<RpmbUnitDescriptor> DeviceManager::ReadRpmbUnitDescriptor() {
  return ReadDescriptor<RpmbUnitDescriptor>(DescriptorType::kUnit,
                                            static_cast<uint8_t>(WellKnownLuns::kRpmb));
}

zx::result<> DeviceManager::SetExceptionEventControl(ExceptionEventControl control) {
  if (exception_event_control_.value == control.value) {
    return zx::ok();
  }

  if (auto result = WriteAttribute(Attributes::wExceptionEventControl, control.value);
      result.is_error()) {
    return result.take_error();
  }
  exception_event_control_.value = control.value;

  return zx::ok();
}

zx::result<ExceptionEventStatus> DeviceManager::GetExceptionEventStatus() {
  auto ee_status_attribute = ReadAttribute(Attributes::wExceptionEventStatus);
  if (ee_status_attribute.is_error()) {
    return ee_status_attribute.take_error();
  }

  ExceptionEventStatus ee_status = {safemath::checked_cast<uint16_t>(ee_status_attribute.value())};
  return zx::ok(ee_status);
}

zx::result<> DeviceManager::PostExceptionEventsTask() {
  zx_status_t status = async::PostTask(controller_.exception_event_dispatcher().async_dispatcher(),
                                       [this] { HandleExceptionEvents(); });
  if (status != ZX_OK) {
    fdf::error("Failed to post Exception Event task: {}", zx_status_get_string(status));
    return zx::error(status);
  }
  return zx::ok();
}

void DeviceManager::HandleExceptionEvents() {
  // An EVENT_ALERT can arrive on the very response (e.g. START STOP UNIT) that a suspend is
  // processing, and this task runs on its own dispatcher. While a power transition is in progress
  // the device is either about to be powered down or still being re-initialized, and SuspendPower()
  // / ResumePower() own the background-operation and exception-event state; skip the event
  // (ResumePower() re-enables background operations anyway).
  if (controller_.IsHardwarePoweredOff() || !IsResumed()) {
    return;
  }
  zx::result<ExceptionEventStatus> ee_status = GetExceptionEventStatus();
  if (ee_status.is_error()) {
    fdf::error("Failed to get Exception Event Status");
    return;
  }
  if (ee_status->urgent_bkops()) {
    if (auto result = HandleBackgroundOpEvent(); result.is_error()) {
      fdf::error("Failed to handle Background Operations Event");
    }
  }
  if (ee_status->too_high_temp() || ee_status->too_low_temp()) {
    // TODO(https://fxbug.dev/42075643): Implement temp exception handler.
    fdf::info("A temperature exception has occurred");
  }
}

zx::result<> DeviceManager::HandleBackgroundOpEvent() {
  zx::result<BackgroundOpStatus> bkop_status = GetBackgroundOpStatus();
  if (bkop_status.is_error()) {
    return bkop_status.take_error();
  }

  if (bkop_status.value() >= urgent_bkop_threshold_) {
    if (zx::result result = EnableBackgroundOp(); result.is_error()) {
      return result.take_error();
    }
  }
  return zx::ok();
}

zx::result<> DeviceManager::ConfigureWriteProtect(inspect::Node &wp_node) {
  zx::result<uint8_t> flag = ReadFlag(Flags::fPowerOnWPEn);
  if (flag.is_error()) {
    return flag.take_error();
  }
  is_power_on_write_protect_enabled_ = flag.value();
  properties_.is_power_on_write_protect_enabled =
      wp_node.CreateBool("is_power_on_write_protect_enabled", is_power_on_write_protect_enabled_);
  properties_.logical_lun_power_on_write_protect =
      wp_node.CreateBool("logical_lun_power_on_write_protect", logical_lun_power_on_write_protect_);
  return zx::ok();
}

void DeviceManager::SetLogicalLunPowerOnWriteProtect(bool value) {
  logical_lun_power_on_write_protect_ = value;
  properties_.logical_lun_power_on_write_protect.Set(value);
}

zx::result<> DeviceManager::ConfigureBackgroundOp(inspect::Node &bkop_node) {
  zx::result<uint8_t> flag = ReadFlag(Flags::fBackgroundOpsEn);
  if (flag.is_error()) {
    return flag.take_error();
  }
  is_background_op_enabled_ = flag.value();
  properties_.is_background_op_enabled =
      bkop_node.CreateBool("is_background_op_enabled", is_background_op_enabled_);

  // Currently we allow background operations in the active state. This may have a performance
  // penalty.
  // TODO(https://fxbug.dev/42075643): We should only perform background operations in the power
  // suspended state.
  if (zx::result<> result = EnableBackgroundOp(); result.is_error()) {
    return result.take_error();
  }

  // For stable performance, set threshold of the Background Operation to `Required, not critical`.
  urgent_bkop_threshold_ = BackgroundOpStatus::kRequiredNotCritical;

  return zx::ok();
}

zx::result<> DeviceManager::EnableBackgroundOp() {
  if (is_background_op_enabled_) {
    return zx::ok();
  }

  if (zx::result<> result = SetFlag(Flags::fBackgroundOpsEn); result.is_error()) {
    return result.take_error();
  }
  is_background_op_enabled_ = true;
  properties_.is_background_op_enabled.Set(is_background_op_enabled_);

  // No need for urgent background operation exceptions.
  ExceptionEventControl control = {exception_event_control_.value};
  control.set_urgent_bkops_en(false);
  if (auto result = SetExceptionEventControl(control); result.is_error()) {
    fdf::warn("Failed to set exception event control: {}", result.status_string());
  }
  return zx::ok();
}

zx::result<> DeviceManager::DisableBackgroundOp(bool enable_urgent_bkops_exception) {
  if (!is_background_op_enabled_) {
    return zx::ok();
  }

  // Only enable urgent background operation exceptions when staying in Active mode. During runtime
  // sleep or system suspend, slot allocation is blocked and no commands are issued until
  // wake/resume (which calls EnableBackgroundOp()), so writing wExceptionEventControl here and
  // clearing it again on wake would waste two Query UPIUs.
  if (enable_urgent_bkops_exception) {
    ExceptionEventControl control = {exception_event_control_.value};
    control.set_urgent_bkops_en(true);
    if (auto result = SetExceptionEventControl(control); result.is_error()) {
      fdf::warn("Failed to set exception event control: {}", result.status_string());
    }
  }

  if (zx::result<> result = ClearFlag(Flags::fBackgroundOpsEn); result.is_error()) {
    return result.take_error();
  }
  is_background_op_enabled_ = false;
  properties_.is_background_op_enabled.Set(is_background_op_enabled_);

  return zx::ok();
}

zx::result<BackgroundOpStatus> DeviceManager::GetBackgroundOpStatus() {
  zx::result<uint32_t> bkop_status_attribute = ReadAttribute(Attributes::bBackgroundOpStatus);
  if (bkop_status_attribute.is_error()) {
    return bkop_status_attribute.take_error();
  }
  if (bkop_status_attribute.value() > BackgroundOpStatus::kCritical) {
    fdf::error("Invalid BackgroundOpStatus: {}", bkop_status_attribute.value());
    return zx::error(ZX_ERR_BAD_STATE);
  }
  BackgroundOpStatus background_op_status =
      static_cast<BackgroundOpStatus>(bkop_status_attribute.value());
  return zx::ok(background_op_status);
}

zx::result<> DeviceManager::ConfigureWriteBooster(inspect::Node &wb_node) {
  if (!GetExtendedUfsFeaturesSupport().writebooster_support()) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  properties_.is_write_booster_enabled =
      wb_node.CreateBool("is_write_booster_enabled", is_write_booster_enabled_);
  properties_.writebooster_buffer_flush_during_hibernate =
      wb_node.CreateBool("writebooster_buffer_flush_during_hibernate", false);
  properties_.writebooster_buffer_flush_enabled =
      wb_node.CreateBool("writebooster_buffer_flush_enabled", is_write_booster_flush_enabled_);

  if (zx::result<> result = EnableWriteBooster(); result.is_error()) {
    fdf::error("Failed to enable WriteBooster: {}", result);
    return result.take_error();
  }

  auto disable_write_booster = fit::defer([&] {
    if (is_write_booster_enabled_) {
      if (zx::result<> result = DisableWriteBooster(); result.is_error()) {
        fdf::error("Failed to disable WriteBooster: {}", result);
      } else {
        fdf::warn("WriteBooster is disabled");
      }
    }
  });

  // Get WriteBooster buffer parameters.
  write_booster_buffer_type_ =
      static_cast<WriteBoosterBufferType>(device_descriptor_.bWriteBoosterBufferType);
  properties_.write_booster_buffer_type = wb_node.CreateUint(
      "write_booster_buffer_type", static_cast<uint8_t>(write_booster_buffer_type_));

  user_space_configuration_option_ = static_cast<UserSpaceConfigurationOption>(
      device_descriptor_.bWriteBoosterBufferPreserveUserSpaceEn);
  properties_.user_space_configuration_option = wb_node.CreateUint(
      "user_space_configuration_option", static_cast<uint8_t>(user_space_configuration_option_));

  // Find the size of the write buffer.
  uint32_t alloc_units = 0;
  if (write_booster_buffer_type_ == WriteBoosterBufferType::kSharedBuffer) {
    alloc_units = betoh32(device_descriptor_.dNumSharedWriteBoosterBufferAllocUnits);
  } else if (write_booster_buffer_type_ == WriteBoosterBufferType::kLuDedicatedBuffer) {
    for (uint8_t lun = 0; lun < max_lun_count_; ++lun) {
      auto unit_descriptor = ReadDescriptor<UnitDescriptor>(DescriptorType::kUnit, lun);
      if (unit_descriptor.is_error()) {
        continue;
      }
      alloc_units = betoh32(unit_descriptor->dLUNumWriteBoosterBufferAllocUnits);
      if (alloc_units > 0) {
        // Found a dedicated buffer from LU.
        write_booster_dedicated_lu_ = lun;
        properties_.write_booster_dedicated_lu =
            wb_node.CreateUint("write_booster_dedicated_lu", write_booster_dedicated_lu_);
        break;
      }
    }
  } else {
    fdf::warn("Not supported WriteBooster buffer type: 0x{:x}",
              static_cast<uint8_t>(write_booster_buffer_type_));
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  if (alloc_units == 0) {
    // Unable to enable WriteBooster due to lack of resources.
    fdf::warn("The WriteBooster buffer size is zero.");
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  uint32_t write_booster_buffer_size_in_bytes =
      alloc_units * static_cast<uint32_t>(geometry_descriptor_.bAllocationUnitSize) *
      (betoh32(geometry_descriptor_.dSegmentSize)) * kSectorSize;
  properties_.write_booster_buffer_size_in_bytes =
      wb_node.CreateUint("write_booster_buffer_size_in_bytes", write_booster_buffer_size_in_bytes);

  zx::result<bool> result = IsWriteBoosterBufferLifeTimeLeft();
  if (result.is_error()) {
    fdf::error("Failed to IsWriteBoosterBufferLifeTimeLeft(): {}", result);
    return result.take_error();
  }
  if (!result.value()) {
    // Unable to enable WriteBooster due to lack of resources.
    fdf::warn("Exceeded its maximum estimated WriteBooster Buffer life time");
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  // TODO(https://fxbug.dev/42075643): Need to handle WRITEBOOSTER_FLUSH_NEEDED exception case.

  disable_write_booster.cancel();
  fdf::info("WriteBooster is enabled");
  return zx::ok();
}

zx::result<bool> DeviceManager::IsWriteBoosterBufferLifeTimeLeft() {
  uint8_t buffer_lun = write_booster_buffer_type_ == WriteBoosterBufferType::kLuDedicatedBuffer
                           ? write_booster_dedicated_lu_
                           : 0;
  zx::result<uint32_t> life_time = ReadAttribute(Attributes::bWBBufferLifeTimeEst, buffer_lun);
  if (life_time.is_error()) {
    return life_time.take_error();
  }
  if (life_time.value()) {
    if (life_time == kExceededWriteBoosterBufferLifeTime) {
      return zx::ok(false);
    }
  }

  return zx::ok(true);
}

zx::result<WriteBoosterFlushState> DeviceManager::QueryWriteBoosterFlushState() {
  if (!is_write_booster_enabled_) {
    return zx::ok(WriteBoosterFlushState::kNotNeeded);
  }

  uint8_t buffer_lun = write_booster_buffer_type_ == WriteBoosterBufferType::kLuDedicatedBuffer
                           ? write_booster_dedicated_lu_
                           : 0;
  // Common idle fast path (1 Query UPIU): per UFS 4.0 section 13.4.18.3 and section 14.3,
  // Table 14.28, bAvailableWriteBoosterBufferSize (IDN 0x1D) reports remaining SLC buffer capacity
  // in 10% increments (0x00..0x0A) in both preserve-user-space and user-space-reduction modes, and
  // entering UFS_SLEEP_PWR_MODE halts fWBBufferFlushDuringHibernate in both modes. Hold off
  // runtime Sleep whenever < 40% available capacity remains and the configured buffer is non-zero
  // (in preserve-user-space mode, high TLC utilization can shrink dCurrentWBBufferSize to 0, where
  // bAvailableWBBufferSize also reads 0).
  zx::result<uint32_t> available_buffer_size =
      ReadAttribute(Attributes::bAvailableWBBufferSize, buffer_lun);
  if (available_buffer_size.is_error()) {
    return available_buffer_size.take_error();
  }
  if (available_buffer_size.value() >= kWriteBoosterFlushThreshold) {
    return zx::ok(WriteBoosterFlushState::kNotNeeded);
  }

  zx::result<uint32_t> current_buffer_size =
      ReadAttribute(Attributes::dCurrentWBBufferSize, buffer_lun);
  if (current_buffer_size.is_error()) {
    return current_buffer_size.take_error();
  }
  if (current_buffer_size.value() == 0) {
    return zx::ok(WriteBoosterFlushState::kNotNeeded);
  }

  zx::result<bool> life_time_left = IsWriteBoosterBufferLifeTimeLeft();
  if (life_time_left.is_error()) {
    return life_time_left.take_error();
  }
  if (!life_time_left.value()) {
    return zx::ok(WriteBoosterFlushState::kLifetimeExhausted);
  }
  return zx::ok(WriteBoosterFlushState::kNeeded);
}

zx::result<> DeviceManager::EnableWriteBooster() {
  // Enable WriteBooster.
  if (zx::result<> result = SetFlag(Flags::fWriteBoosterEn); result.is_error()) {
    return result.take_error();
  }
  is_write_booster_enabled_ = true;
  properties_.is_write_booster_enabled.Set(is_write_booster_enabled_);

  // Enable WriteBooster buffer flush during hibernate.
  if (zx::result<> result = SetFlag(Flags::fWBBufferFlushDuringHibernate); result.is_error()) {
    return result.take_error();
  }
  properties_.writebooster_buffer_flush_during_hibernate.Set(true);

  // TODO(https://fxbug.dev/42075643): For Samsung Exynos, ignore this flush behaviour due to the
  // quirk of not supporting manual flush.
  // Manual active-mode buffer flush (fWBBufferFlushEn) is enabled on demand by EnterRuntimeSleep()
  // when QueryWriteBoosterFlushState() reports that the buffer is below its threshold, avoiding a
  // redundant SetFlag on every PowerDown resume and ClearFlag on the next runtime sleep entry.
  is_write_booster_flush_enabled_ = false;
  properties_.writebooster_buffer_flush_enabled.Set(is_write_booster_flush_enabled_);

  return zx::ok();
}

zx::result<> DeviceManager::SetWriteBoosterBufferFlush(bool enable) {
  if (is_write_booster_flush_enabled_ == enable) {
    return zx::ok();
  }
  zx::result<> result =
      enable ? SetFlag(Flags::fWBBufferFlushEn) : ClearFlag(Flags::fWBBufferFlushEn);
  if (result.is_error()) {
    return result.take_error();
  }
  is_write_booster_flush_enabled_ = enable;
  properties_.writebooster_buffer_flush_enabled.Set(is_write_booster_flush_enabled_);
  return zx::ok();
}

zx::result<> DeviceManager::DisableWriteBooster() {
  // Disable WriteBooster buffer flush.
  if (zx::result<> result = SetWriteBoosterBufferFlush(false); result.is_error()) {
    return result.take_error();
  }

  // Disable WriteBooster buffer flush during hibernate.
  if (zx::result<> result = ClearFlag(Flags::fWBBufferFlushDuringHibernate); result.is_error()) {
    return result.take_error();
  }
  properties_.writebooster_buffer_flush_during_hibernate.Set(false);

  // Disable WriteBooster.
  if (zx::result<> result = ClearFlag(Flags::fWriteBoosterEn); result.is_error()) {
    return result.take_error();
  }
  is_write_booster_enabled_ = false;
  properties_.is_write_booster_enabled.Set(is_write_booster_enabled_);

  return zx::ok();
}

zx::result<> DeviceManager::InitReferenceClock(inspect::Node &controller_node) {
  properties_.reference_clock = controller_node.CreateString("reference_clock", "");
  return ConfigureReferenceClock();
}

zx::result<> DeviceManager::ConfigureReferenceClock() {
  // Intel UFSHCI reference clock = 19.2MHz
  const AttributeReferenceClock reference_clock = controller_.intel_quirk()
                                                      ? AttributeReferenceClock::k19_2MHz
                                                      : AttributeReferenceClock::k38_4MHz;

  // Per JEDEC JESD220, bRefClkFreq is a persistent attribute retained across power cycles, and
  // redundant writes can incur flash/NVRAM write latency and wear. Only write it when the device
  // reports a different frequency. If it cannot be read, write it anyway unless the read timed out:
  // the write would then most likely time out as well.
  zx::result<uint32_t> current_reference_clock = ReadAttribute(Attributes::bRefClkFreq);
  if (current_reference_clock.is_error()) {
    if (current_reference_clock.status_value() == ZX_ERR_TIMED_OUT) {
      fdf::error("Timed out reading bRefClkFreq");
      return current_reference_clock.take_error();
    }
    fdf::warn("Failed to read bRefClkFreq, writing it unconditionally: {}",
              current_reference_clock);
  }
  if (current_reference_clock.is_error() ||
      current_reference_clock.value() != static_cast<uint32_t>(reference_clock)) {
    if (auto result = WriteAttribute(Attributes::bRefClkFreq, reference_clock); result.is_error()) {
      return result.take_error();
    }
  }

  std::string reference_clock_string;
  switch (reference_clock) {
    case AttributeReferenceClock::k19_2MHz:
      reference_clock_string = "19.2 MHz";
      break;
    case AttributeReferenceClock::k26MHz:
      reference_clock_string = "26 MHz";
      break;
    case AttributeReferenceClock::k38_4MHz:
      reference_clock_string = "38.4 MHz";
      break;
    case AttributeReferenceClock::kObsolete:
      reference_clock_string = "52 MHz (Obsolete))";
      break;
    default:
      return zx::error(ZX_ERR_INVALID_ARGS);
  }
  properties_.reference_clock.Set(reference_clock_string);

  return zx::ok();
}

namespace {

// Converts a raw UniPro PA_Granularity (1..6, MIPI UniPro v2.0 section 5.8.3) to microseconds, or
// std::nullopt if out of range.
constexpr std::optional<uint32_t> PaGranularityToUs(uint32_t granularity) {
  switch (granularity) {
    case 1:
      return 1;
    case 2:
      return 4;
    case 3:
      return 8;
    case 4:
      return 16;
    case 5:
      return 32;
    case 6:
      return 100;
    default:
      return std::nullopt;
  }
}

}  // namespace

bool DeviceManager::NeedsUniproTimingQuirks() const {
  return controller_.intel_quirk() || controller_.increment_host_pa_tactivate_quirk() ||
         GetDeviceQuirks().any();
}

zx::result<> DeviceManager::InitUniproAttributes(inspect::Node &unipro_node) {
  properties_.remote_version = unipro_node.CreateUint("remote_version", 0);
  properties_.local_version = unipro_node.CreateUint("local_version", 0);
  properties_.host_t_activate = unipro_node.CreateUint("host_t_activate", 0);
  properties_.device_t_activate = unipro_node.CreateUint("device_t_activate", 0);
  properties_.host_granularity = unipro_node.CreateUint("host_granularity", 0);
  properties_.device_granularity = unipro_node.CreateUint("device_granularity", 0);
  properties_.host_hibern8_time = unipro_node.CreateUint("host_hibern8_time", 0);
  const DeviceQuirks device_quirks = GetDeviceQuirks();
  properties_.host_pa_tactivate_quirk = unipro_node.CreateBool(
      "host_pa_tactivate_quirk", controller_.increment_host_pa_tactivate_quirk());
  properties_.peer_pa_tactivate_quirk = unipro_node.CreateBool(
      "peer_pa_tactivate_quirk", device_quirks.ensure_peer_pa_tactivate_gt_host);
  properties_.host_pa_hibern8time_quirk = unipro_node.CreateBool(
      "host_pa_hibern8time_quirk", device_quirks.increment_host_pa_hibern8time);

  // Query static UniPro version and granularity attributes once during initial boot; PowerDown
  // resume reuses the cached granularities in ConfigureUniproAttributes().
  // UniPro Version: 7~15 = Above 2.0, 6 = 2.0, 5 = 1.8, 4 = 1.61, 3 = 1.6, 2 = 1.41, 1 = 1.40.
  zx::result<uint32_t> remote_version = DmeGet(PA_RemoteVerInfo);
  if (remote_version.is_error()) {
    return remote_version.take_error();
  }
  zx::result<uint32_t> local_version = DmeGet(PA_LocalVerInfo);
  if (local_version.is_error()) {
    return local_version.take_error();
  }
  zx::result<uint32_t> host_granularity = DmeGet(PA_Granularity);
  if (host_granularity.is_error()) {
    return host_granularity.take_error();
  }
  zx::result<uint32_t> device_granularity = DmePeerGet(PA_Granularity);
  if (device_granularity.is_error()) {
    return device_granularity.take_error();
  }
  cached_host_granularity_ = host_granularity.value();
  cached_device_granularity_ = device_granularity.value();
  properties_.remote_version.Set(remote_version.value());
  properties_.local_version.Set(local_version.value());
  properties_.host_granularity.Set(host_granularity.value());
  properties_.device_granularity.Set(device_granularity.value());

  return ConfigureUniproAttributes();
}

zx::result<> DeviceManager::ConfigureUniproAttributes() {
  Ufs::ScopedAutoHibernateDisable ah8_guard(controller_);

  // Initial boot logs applied timing quirks at info level; each PowerDown resume re-applies the
  // same values, so log those at debug level to keep resume quiet.
  const bool initial_config = !unipro_timing_configured_;

  // UniPro automatically sets timing information such as PA_TActivate through the
  // PACP_CAP_EXT1_ind command during Link Startup operation.
  zx::result<uint32_t> host_t_activate_res = DmeGet(PA_TActivate);
  if (host_t_activate_res.is_error()) {
    return host_t_activate_res.take_error();
  }
  uint32_t host_t_activate = host_t_activate_res.value();

  if (controller_.increment_host_pa_tactivate_quirk()) {
    if (!cached_initial_host_t_activate_.has_value()) {
      cached_initial_host_t_activate_ = host_t_activate;
    }
    // Certain UFSHCI host controllers need +1 PA_Granularity unit on local PA_TActivate so the
    // M-PHY RX has enough wake margin on Hibern8 exit. Apply this before peer PA_TActivate
    // comparisons so peer margins are computed against the updated local value. An out-of-range
    // value is rejected by the DME_SET ConfigResultCode, which is propagated below.
    const uint32_t target_host_t_activate =
        safemath::ClampAdd(*cached_initial_host_t_activate_, 1u);
    if (zx::result<> result = DmeSet(PA_TActivate, target_host_t_activate); result.is_error()) {
      fdf::error("Failed to set PA_TActivate = {} for timing quirk: {}", target_host_t_activate,
                 result);
      return result.take_error();
    }
    host_t_activate = target_host_t_activate;
    if (initial_config) {
      fdf::info("Applied host UniPro timing quirk (host_t_activate={})", host_t_activate);
    } else {
      fdf::debug("Applied host UniPro timing quirk (host_t_activate={})", host_t_activate);
    }
  }

  if (controller_.intel_quirk()) {
    // Intel Lake-field UFSHCI has a quirk. We need to add 200us to the PEER's PA_TActivate.
    if (zx::result<> result = DmePeerSet(PA_TActivate, safemath::ClampAdd(host_t_activate, 2u));
        result.is_error()) {
      return result.take_error();
    }
  }

  zx::result<uint32_t> device_t_activate_res = DmePeerGet(PA_TActivate);
  if (device_t_activate_res.is_error()) {
    return device_t_activate_res.take_error();
  }
  uint32_t device_t_activate = device_t_activate_res.value();

  // InitUniproAttributes() caches both granularities before its first call here, and
  // RestoreDeviceAndLinkConfig() only runs after a successful init.
  ZX_ASSERT(cached_host_granularity_.has_value() && cached_device_granularity_.has_value());
  const uint32_t host_granularity = *cached_host_granularity_;
  const uint32_t device_granularity = *cached_device_granularity_;

  const DeviceQuirks device_quirks = GetDeviceQuirks();
  if (device_quirks.ensure_peer_pa_tactivate_gt_host) {
    // Compare in microseconds because host and peer may report different PA_Granularity scales.
    const std::optional<uint32_t> host_gran_us = PaGranularityToUs(host_granularity);
    const std::optional<uint32_t> peer_gran_us = PaGranularityToUs(device_granularity);
    if (host_gran_us.has_value() && peer_gran_us.has_value()) {
      const uint64_t host_t_activate_us =
          static_cast<uint64_t>(host_t_activate) * static_cast<uint64_t>(*host_gran_us);
      const uint64_t peer_t_activate_us =
          static_cast<uint64_t>(device_t_activate) * static_cast<uint64_t>(*peer_gran_us);
      if (host_t_activate_us >= peer_t_activate_us) {
        const uint64_t new_peer = (host_t_activate_us / static_cast<uint64_t>(*peer_gran_us)) + 1;
        const uint32_t new_peer_t_activate = safemath::saturated_cast<uint32_t>(new_peer);
        if (zx::result<> result = DmePeerSet(PA_TActivate, new_peer_t_activate);
            result.is_error()) {
          fdf::error("Failed to set peer PA_TActivate = {} for timing quirk: {}",
                     new_peer_t_activate, result);
          return result.take_error();
        }
        device_t_activate = new_peer_t_activate;
      }
    } else {
      // A granularity outside the UniPro 1..6 encoding cannot be converted to microseconds, so
      // the peer margin cannot be computed; leave the link-startup value in place.
      fdf::warn("Invalid PA_Granularity (host={}, peer={}); skipping peer PA_TActivate tuning",
                host_granularity, device_granularity);
    }
  }

  std::optional<uint32_t> applied_hibern8_time;
  if (device_quirks.increment_host_pa_hibern8time) {
    if (!cached_initial_host_hibern8_time_.has_value()) {
      zx::result<uint32_t> host_hibern8_time = DmeGet(PA_Hibern8Time);
      if (host_hibern8_time.is_error()) {
        fdf::error("Failed to read PA_Hibern8Time for timing quirk: {}", host_hibern8_time);
        return host_hibern8_time.take_error();
      }
      cached_initial_host_hibern8_time_ = host_hibern8_time.value();
    }
    const uint32_t new_hibern8_time = safemath::ClampAdd(*cached_initial_host_hibern8_time_, 1u);
    if (zx::result<> result = DmeSet(PA_Hibern8Time, new_hibern8_time); result.is_error()) {
      fdf::error("Failed to set PA_Hibern8Time = {} for timing quirk: {}", new_hibern8_time,
                 result);
      return result.take_error();
    }
    properties_.host_hibern8_time.Set(new_hibern8_time);
    applied_hibern8_time = new_hibern8_time;
  }

  if (device_quirks.any()) {
    if (initial_config) {
      fdf::info("Applied device UniPro timing quirks (device_t_activate={}, host_hibern8_time={})",
                device_t_activate, applied_hibern8_time.value_or(0));
    } else {
      fdf::debug("Applied device UniPro timing quirks (device_t_activate={}, host_hibern8_time={})",
                 device_t_activate, applied_hibern8_time.value_or(0));
    }
  }

  properties_.host_t_activate.Set(host_t_activate);
  properties_.device_t_activate.Set(device_t_activate);
  unipro_timing_configured_ = true;

  return zx::ok();
}

zx::result<DeviceManager::UicPowerModeResult> DeviceManager::InitUicPowerMode(
    inspect::Node &unipro_node, bool fail_on_degraded_lanes) {
  properties_.pa_active_tx_data_lanes = unipro_node.CreateUint("PA_ActiveTxDataLanes", 0);
  properties_.pa_active_rx_data_lanes = unipro_node.CreateUint("PA_ActiveRxDataLanes", 0);
  properties_.pa_max_rx_hs_gear = unipro_node.CreateUint("PA_MaxRxHSGear", 0);
  properties_.pa_tx_gear = unipro_node.CreateUint("PA_TxGear", 0);
  properties_.pa_rx_gear = unipro_node.CreateUint("PA_RxGear", 0);
  properties_.tx_termination = unipro_node.CreateBool("tx_termination", false);
  properties_.rx_termination = unipro_node.CreateBool("rx_termination", false);
  properties_.pa_hs_series = unipro_node.CreateUint("PA_HSSeries", 0);
  properties_.power_mode = unipro_node.CreateUint("power_mode", 0);
  return ConfigureUicPowerMode(fail_on_degraded_lanes);
}

zx::result<DeviceManager::UicPowerModeResult> DeviceManager::ConfigureUicPowerMode(
    bool fail_on_degraded_lanes) {
  Ufs::ScopedAutoHibernateDisable ah8_guard(controller_);

  // Re-read connected lanes after every link startup (initial boot and PowerDown resume) because
  // only lanes that link startup connected can be made active (JESD220F section 9.6.6). A value
  // of 0 means no connected lane.
  zx::result<uint32_t> tx_lanes_res = DmeGet(PA_ConnectedTxDataLanes);
  if (tx_lanes_res.is_error()) {
    return tx_lanes_res.take_error();
  }
  zx::result<uint32_t> rx_lanes_res = DmeGet(PA_ConnectedRxDataLanes);
  if (rx_lanes_res.is_error()) {
    return rx_lanes_res.take_error();
  }
  const uint32_t tx_lanes = tx_lanes_res.value();
  const uint32_t rx_lanes = rx_lanes_res.value();
  if (tx_lanes == 0 || rx_lanes == 0) {
    fdf::error("Invalid connected data lane count: tx={}, rx={}", tx_lanes, rx_lanes);
    return zx::error(ZX_ERR_BAD_STATE);
  }

  // Compare connected lanes against min(local available, opposite-end peer available) before
  // notifying kPrePowerModeChange so a degraded return does not leave the PHY prepared for a mode
  // change that will not run, and a 1-lane peer on a 2-lane host does not trigger a false reset
  // (JESD220F section 9.6.6 Table 9.2: host TX connects to peer RX and host RX to peer TX).
  //
  // Available lane counts are static, so each is read once and reused across PowerDown resumes.
  // A failed or zero read is logged and leaves the count unknown, which skips the check for that
  // direction. A timed-out read fails instead: later UIC commands would most likely time out as
  // well (5 s each).
  auto read_avail_lanes = [](std::optional<uint32_t> &cached, const char *label,
                             auto read) -> zx::result<> {
    if (cached.has_value()) {
      return zx::ok();
    }
    zx::result<uint32_t> res = read();
    if (res.status_value() == ZX_ERR_TIMED_OUT) {
      fdf::error("Timed out reading {}", label);
      return res.take_error();
    }
    if (res.is_error()) {
      fdf::warn("Failed to read {} for degraded-lane check: {}", label, res);
    } else if (res.value() == 0) {
      fdf::warn("Unexpected {} = 0 during degraded-lane check", label);
    } else {
      cached = res.value();
    }
    return zx::ok();
  };
  if (zx::result<> result =
          read_avail_lanes(cached_local_avail_tx_lanes_, "local PA_AvailTxDataLanes",
                           [&] { return DmeGet(PA_AvailTxDataLanes); });
      result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result =
          read_avail_lanes(cached_local_avail_rx_lanes_, "local PA_AvailRxDataLanes",
                           [&] { return DmeGet(PA_AvailRxDataLanes); });
      result.is_error()) {
    return result.take_error();
  }

  // Connected lanes can only be below min(local, peer) when they are below the local count, so the
  // peer count is read (DME_PEER_GET) only then.
  bool degraded_lanes = false;
  if (cached_local_avail_tx_lanes_.has_value() && tx_lanes < *cached_local_avail_tx_lanes_) {
    if (zx::result<> result =
            read_avail_lanes(cached_peer_avail_rx_lanes_, "peer PA_AvailRxDataLanes",
                             [&] { return DmePeerGet(PA_AvailRxDataLanes); });
        result.is_error()) {
      return result.take_error();
    }
    if (cached_peer_avail_rx_lanes_.has_value() && tx_lanes < *cached_peer_avail_rx_lanes_) {
      fdf::warn("Connected TX data lanes ({}) lower than available (local={}, peer_rx={})",
                tx_lanes, *cached_local_avail_tx_lanes_, *cached_peer_avail_rx_lanes_);
      degraded_lanes = true;
    }
  }
  if (cached_local_avail_rx_lanes_.has_value() && rx_lanes < *cached_local_avail_rx_lanes_) {
    if (zx::result<> result =
            read_avail_lanes(cached_peer_avail_tx_lanes_, "peer PA_AvailTxDataLanes",
                             [&] { return DmePeerGet(PA_AvailTxDataLanes); });
        result.is_error()) {
      return result.take_error();
    }
    if (cached_peer_avail_tx_lanes_.has_value() && rx_lanes < *cached_peer_avail_tx_lanes_) {
      fdf::warn("Connected RX data lanes ({}) lower than available (local={}, peer_tx={})",
                rx_lanes, *cached_local_avail_rx_lanes_, *cached_peer_avail_tx_lanes_);
      degraded_lanes = true;
    }
  }
  if (degraded_lanes && fail_on_degraded_lanes) {
    return zx::ok(UicPowerModeResult::kDegradedLanes);
  }

  if (zx::result<> result = controller_.Notify(NotifyEvent::kPrePowerModeChange, 0);
      result.is_error()) {
    return result.take_error();
  }

  // Query static local and peer max HS-GEAR once at initial boot and reuse them across PowerDown
  // resumes (HS-GEAR1..5, JESD220F section 8.4). A value of 0 means no HS gear is supported.
  uint32_t max_rx_hs_gear = 0;
  uint32_t peer_max_rx_hs_gear = 0;
  if (cached_max_rx_hs_gear_.has_value() && cached_peer_max_rx_hs_gear_.has_value()) {
    max_rx_hs_gear = *cached_max_rx_hs_gear_;
    peer_max_rx_hs_gear = *cached_peer_max_rx_hs_gear_;
  } else {
    zx::result<uint32_t> max_rx_hs_gear_res = DmeGet(PA_MaxRxHSGear);
    if (max_rx_hs_gear_res.is_error()) {
      return max_rx_hs_gear_res.take_error();
    }
    zx::result<uint32_t> peer_max_rx_hs_gear_res = DmePeerGet(PA_MaxRxHSGear);
    if (peer_max_rx_hs_gear_res.is_error()) {
      return peer_max_rx_hs_gear_res.take_error();
    }
    if (max_rx_hs_gear_res.value() == 0 || peer_max_rx_hs_gear_res.value() == 0) {
      fdf::error("No shared HS gear supported: local={}, peer={}", max_rx_hs_gear_res.value(),
                 peer_max_rx_hs_gear_res.value());
      return zx::error(ZX_ERR_NOT_SUPPORTED);
    }

    max_rx_hs_gear = max_rx_hs_gear_res.value();
    peer_max_rx_hs_gear = peer_max_rx_hs_gear_res.value();
    cached_max_rx_hs_gear_ = max_rx_hs_gear;
    cached_peer_max_rx_hs_gear_ = peer_max_rx_hs_gear;
  }
  const uint32_t hs_gear = std::min(max_rx_hs_gear, peer_max_rx_hs_gear);

  // UFS 4.0 (JESD220F) section 9.6.6, Table 9.2 note specifies that a device supports one TX and
  // one RX lane, or two of each. Clamp asymmetric connected counts to the smaller side so we never
  // request an asymmetric power mode.
  const uint32_t active_lanes = std::min(tx_lanes, rx_lanes);
  if (tx_lanes != rx_lanes) {
    fdf::warn(
        "Asymmetric connected data lanes (tx={}, rx={}); programming {} active lane(s) per "
        "direction",
        tx_lanes, rx_lanes, active_lanes);
  }
  if (zx::result<> result = DmeSet(PA_ActiveTxDataLanes, active_lanes); result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result = DmeSet(PA_ActiveRxDataLanes, active_lanes); result.is_error()) {
    return result.take_error();
  }

  // Set HS-GEAR to the highest gear both endpoints support.
  if (zx::result<> result = DmeSet(PA_TxGear, hs_gear); result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result = DmeSet(PA_RxGear, hs_gear); result.is_error()) {
    return result.take_error();
  }

  // Set termination.
  // HS-MODE = ON / LS-MODE = OFF
  if (zx::result<> result = DmeSet(PA_TxTermination, true); result.is_error()) {
    return result.take_error();
  }

  // HS-MODE = ON / LS-MODE = OFF
  if (zx::result<> result = DmeSet(PA_RxTermination, true); result.is_error()) {
    return result.take_error();
  }

  // Set HSSeries (A = 1, B = 2)
  constexpr uint32_t kHsSeries = 2;
  if (zx::result<> result = DmeSet(PA_HSSeries, kHsSeries); result.is_error()) {
    return result.take_error();
  }

  // PA_TxHsAdaptType only exists from UniPro 1.8 (HS-G4); for lower gears NO_ADAPT is default,
  // so a rejected DME_SET is treated as non-fatal.
  constexpr uint32_t kPaInitialAdapt = 1;
  constexpr uint32_t kPaNoAdapt = 3;
  constexpr uint32_t kMinAdaptGear = 4;
  const bool needs_adapt = hs_gear >= kMinAdaptGear;
  const uint32_t adapt_type = needs_adapt ? kPaInitialAdapt : kPaNoAdapt;
  if (zx::result<> result = DmeSet(PA_TxHsAdaptType, adapt_type); result.is_error()) {
    if (needs_adapt) {
      return result.take_error();
    }
    fdf::warn("Failed to set PA_TxHsAdaptType = NO_ADAPT for HS-G{}; continuing: {}", hs_gear,
              result);
  }

  // Set Timeout values.
  if (zx::result<> result = DmeSet(PA_PWRModeUserData0, DL_FC0ProtectionTimeOutVal_Default);
      result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result = DmeSet(PA_PWRModeUserData1, DL_TC0ReplayTimeOutVal_Default);
      result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result = DmeSet(PA_PWRModeUserData2, DL_AFC0ReqTimeOutVal_Default);
      result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result = DmeSet(PA_PWRModeUserData3, DL_FC0ProtectionTimeOutVal_Default);
      result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result = DmeSet(PA_PWRModeUserData4, DL_TC0ReplayTimeOutVal_Default);
      result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result = DmeSet(PA_PWRModeUserData5, DL_AFC0ReqTimeOutVal_Default);
      result.is_error()) {
    return result.take_error();
  }

  if (zx::result<> result =
          DmeSet(DME_LocalFC0ProtectionTimeOutVal, DL_FC0ProtectionTimeOutVal_Default);
      result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result = DmeSet(DME_LocalTC0ReplayTimeOutVal, DL_TC0ReplayTimeOutVal_Default);
      result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result = DmeSet(DME_LocalAFC0ReqTimeOutVal, DL_AFC0ReqTimeOutVal_Default);
      result.is_error()) {
    return result.take_error();
  }

  // Set TX/RX PWRMode.
  // TX[3:0], RX[7:4]
  // Fast_Mode=1, Slow_Mode=2, FastAuto_Mode=4, SlowAuto_Mode=5
  constexpr uint32_t kFastMode = 1;
  constexpr uint32_t kRxBitShift = 4;
  constexpr uint32_t kPwrMode = kFastMode << kRxBitShift | kFastMode;
  if (zx::result<> result = DmeSet(PA_PWRMode, kPwrMode); result.is_error()) {
    LogRejectedPowerMode(active_lanes, active_lanes, hs_gear, adapt_type, kPwrMode, result);
    return result.take_error();
  }

  // Wait for power mode changed.
  auto wait_for_completion = [&]() -> bool {
    return InterruptStatusReg::Get().ReadFrom(&controller_.GetMmio()).uic_power_mode_status();
  };
  fbl::String timeout_message = "Timeout waiting for Power Mode Change";
  if (zx_status_t status = controller_.WaitWithTimeout(
          wait_for_completion, zx::usec(kDeviceInitTimeoutUs), timeout_message);
      status != ZX_OK) {
    controller_.DumpErrorRegisters();
    return zx::error(status);
  }
  // Clear 'Power Mode completion status'
  InterruptStatusReg::Get().FromValue(0).set_uic_power_mode_status(true).WriteTo(
      &controller_.GetMmio());

  HostControllerStatusReg::PowerModeStatus power_mode_status =
      HostControllerStatusReg::Get()
          .ReadFrom(&controller_.GetMmio())
          .uic_power_mode_change_request_status();
  if (power_mode_status != HostControllerStatusReg::PowerModeStatus::kPowerLocal) {
    fdf::error("Failed to change power mode: power_mode_status = 0x{:x}",
               static_cast<uint32_t>(power_mode_status));
    controller_.DumpErrorRegisters();
    return zx::error(ZX_ERR_BAD_STATE);
  }

  if (zx::result<> result = controller_.Notify(NotifyEvent::kPostPowerModeChange, 0);
      result.is_error()) {
    return result.take_error();
  }

  if (controller_.intel_quirk()) {
    //  Intel Lake-field UFSHCI has a quirk. We need to wait 1250us and clear dme error.
    usleep(1250);
    // Test with dme_peer_get to make sure there are no errors.
    zx::result<uint32_t> device_granularity = DmePeerGet(PA_Granularity);
    if (device_granularity.is_error()) {
      return device_granularity.take_error();
    }
  }

  properties_.pa_active_tx_data_lanes.Set(active_lanes);
  properties_.pa_active_rx_data_lanes.Set(active_lanes);
  properties_.pa_max_rx_hs_gear.Set(max_rx_hs_gear);
  properties_.pa_tx_gear.Set(hs_gear);
  properties_.pa_rx_gear.Set(hs_gear);
  properties_.tx_termination.Set(true);
  properties_.rx_termination.Set(true);
  properties_.pa_hs_series.Set(kHsSeries);
  properties_.power_mode.Set(kPwrMode);

  if (!uic_power_mode_logged_) {
    fdf::info("Configured UIC power mode: HS-G{}, tx_lanes={}, rx_lanes={}", hs_gear, active_lanes,
              active_lanes);
    uic_power_mode_logged_ = true;
  }

  return zx::ok(UicPowerModeResult::kConfigured);
}

void DeviceManager::LogRejectedPowerMode(uint32_t tx_lanes, uint32_t rx_lanes, uint32_t gear,
                                         uint32_t adapt_type, uint32_t pwr_mode,
                                         const zx::result<> &status) {
  // Snapshot error registers before the diagnostic DME reads below so HCS/IS/UEC* reflect the
  // rejected PA_PWRMode rather than any side effect or timeout from the best-effort reads.
  controller_.DumpErrorRegisters();

  // Skip remaining MIB reads once a UIC command times out (5 s each) so a stuck UIC path does not
  // stall bring-up or error recovery behind 7 sequential timeouts.
  bool timed_out = status.status_value() == ZX_ERR_TIMED_OUT;
  auto read_mib = [&](auto read_fn, bool hex = false) -> std::string {
    if (timed_out) {
      return "skipped";
    }
    const zx::result<uint32_t> val = read_fn();
    if (val.status_value() == ZX_ERR_TIMED_OUT) {
      timed_out = true;
    }
    return FormatMibResult(val, hex);
  };

  const std::string conn_tx = read_mib([&] { return DmeGet(PA_ConnectedTxDataLanes); });
  const std::string conn_rx = read_mib([&] { return DmeGet(PA_ConnectedRxDataLanes); });
  const std::string avail_tx = read_mib([&] { return DmeGet(PA_AvailTxDataLanes); });
  const std::string avail_rx = read_mib([&] { return DmeGet(PA_AvailRxDataLanes); });
  const std::string local_max_gear = read_mib([&] { return DmeGet(PA_MaxRxHSGear); });
  const std::string peer_max_gear = read_mib([&] { return DmePeerGet(PA_MaxRxHSGear); });
  const std::string current_pwr_mode = read_mib([&] { return DmeGet(PA_PWRMode); }, /*hex=*/true);

  fdf::error(
      "PA_PWRMode=0x{:02x} rejected ({}): req(tx_lanes={}, rx_lanes={}, gear={}, adapt={}), "
      "conn(tx={}, rx={}), avail(tx={}, rx={}), max_rx_hs_gear(local={}, peer={}), "
      "current_pwr_mode={}",
      pwr_mode, status, tx_lanes, rx_lanes, gear, adapt_type, conn_tx, conn_rx, avail_tx, avail_rx,
      local_max_gear, peer_max_gear, current_pwr_mode);
}

void DeviceManager::ForgetLinkCapabilities() {
  cached_max_rx_hs_gear_.reset();
  cached_peer_max_rx_hs_gear_.reset();
  cached_local_avail_tx_lanes_.reset();
  cached_local_avail_rx_lanes_.reset();
  cached_peer_avail_tx_lanes_.reset();
  cached_peer_avail_rx_lanes_.reset();
  cached_host_granularity_.reset();
  cached_device_granularity_.reset();
  cached_initial_host_t_activate_.reset();
  cached_initial_host_hibern8_time_.reset();
  unipro_timing_configured_ = false;
  uic_power_mode_logged_ = false;
  std::scoped_lock lock(power_lock_);
  current_power_mode_ = UfsPowerMode::kPowerDown;
  current_power_condition_ = scsi::PowerCondition::kIdle;
  current_link_state_ = LinkState::kOff;
}

zx::result<> DeviceManager::RestoreDeviceAndLinkConfig() {
  // exception_event_control_ caches the device's wExceptionEventControl attribute (which exception
  // events, e.g. urgent background operations, the device flags in response UPIUs) so that
  // SetExceptionEventControl() can skip writes that would not change it. The power cycle or link
  // reset cleared volatile device flags and attributes to their defaults (0), so drop the cached
  // values; otherwise a later SetExceptionEventControl() or EnableBackgroundOp() would skip the
  // write and leave the device with those features disabled.
  exception_event_control_ = ExceptionEventControl{0};
  is_background_op_enabled_ = false;
  properties_.is_background_op_enabled.Set(false);

  if (zx::result<> result = ConfigureReferenceClock(); result.is_error()) {
    return result.take_error();
  }

  if (!controller_.qemu_quirk()) {
    // Without timing quirks the UniPro attribute reads are diagnostic only; when a host or device
    // timing quirk applies, re-apply the volatile PA_TActivate / PA_Hibern8Time overrides lost
    // across PowerDown reset and link startup.
    if (NeedsUniproTimingQuirks()) {
      if (zx::result<> result = ConfigureUniproAttributes(); result.is_error()) {
        return result.take_error();
      }
    }
    if (zx::result<UicPowerModeResult> result = ConfigureUicPowerMode(); result.is_error()) {
      return result.take_error();
    }
    if (device_descriptor_.bInitActiveICCLevel != kHighestActiveIcclevel) {
      if (zx::result<> result = WriteAttribute(Attributes::bActiveIccLevel, kHighestActiveIcclevel);
          result.is_error()) {
        return result.take_error();
      }
    }
  }

  if (is_write_booster_enabled_) {
    if (zx::result<> result = EnableWriteBooster(); result.is_error()) {
      fdf::warn("Failed to re-enable WriteBooster on resume: {}", result);
    }
  }

  // A PowerDown suspend removes VCC/VCCQ, which resets fPowerOnWPEn (JESD220). Only re-read the
  // flag if it was previously enabled so we do not pay a ReadFlag Query UPIU on every resume when
  // power-on write protect is unused.
  if (is_power_on_write_protect_enabled_) {
    if (zx::result<uint8_t> flag = ReadFlag(Flags::fPowerOnWPEn); flag.is_ok()) {
      const bool enabled = flag.value() != 0;
      if (enabled != is_power_on_write_protect_enabled_) {
        fdf::warn("fPowerOnWPEn changed across PowerDown suspend: {} -> {}",
                  is_power_on_write_protect_enabled_, enabled);
        is_power_on_write_protect_enabled_ = enabled;
        properties_.is_power_on_write_protect_enabled.Set(enabled);
      }
    } else {
      fdf::warn("Failed to re-read fPowerOnWPEn on resume: {}", flag);
    }
  }

  return zx::ok();
}

zx::result<> DeviceManager::SetPowerCondition(scsi::PowerCondition target_power_condition) {
  if (current_power_condition_ == target_power_condition) {
    return zx::ok();
  }

  auto scsi_lun = Ufs::TranslateUfsLunToScsiLun(static_cast<uint8_t>(WellKnownLuns::kUfsDevice));
  if (scsi_lun.is_error()) {
    return scsi_lun.take_error();
  }

  // Send START STOP UNIT to change power mode; retry if the device returns NOT READY.
  zx_status_t status = ZX_ERR_INTERNAL;
  for (int retry = 0; retry < kMaxRetries; ++retry) {
    status = controller_.StartStopUnit(kPlaceholderTarget, scsi_lun.value(),
                                       /*immed*/ false, target_power_condition);
    if (status != ZX_ERR_UNAVAILABLE) {
      break;
    }
    // A UNIT ATTENTION is cleared by the report itself, so retry immediately once; only back off
    // if the device is still not ready ("becoming ready") after that.
    if (retry > 0) {
      zx::nanosleep(zx::deadline_after(kUnavailableRetryDelay));
    }
  }
  if (status != ZX_OK) {
    fdf::error("Failed to send START STOP UNIT SCSI command: {}", zx_status_get_string(status));
    return zx::error(status);
  }

  current_power_condition_ = target_power_condition;
  return zx::ok();
}

zx::result<> DeviceManager::SuspendPower() {
  // Hold the link active for the whole sequence; the runtime idle timer re-arms on release and
  // stays out of the way while the device is suspended (IsResumed() is false).
  Ufs::ScopedLinkActive link_active(controller_);

  // PowerDown removes VCC/VCCQ from the device, which clears fPowerOnWPEn (JESD220) and would
  // silently turn a power-on write-protected LU writable. We achieve protection by staying in
  // Sleep (device Idle, link Hibern8, VCC retained) instead, which only drops the link.
  const bool supports_power_down = controller_.SupportsPowerDownSuspend();
  bool power_down = supports_power_down && !IsLogicalLunPowerOnWriteProtect();
  if (supports_power_down && !power_down && !power_down_blocked_) {
    fdf::info("A power-on write-protected LU is present; using Sleep instead of PowerDown suspend");
    power_down_blocked_ = true;
  }
  // TODO(https://fxbug.dev/588007498): PowerDown collapses the host controller power domain, which
  // discards programmed inline encryption keys. Until key restore is wired through the inline
  // encryption provider on resume, stay in Sleep (link hibernate, controller powered) whenever keys
  // are live so that encrypted I/O continues to work after resume.
  if (power_down && controller_.HasProgrammedCryptoKeys()) {
    fdf::info("Inline encryption keys are programmed; using Sleep instead of PowerDown suspend");
    power_down = false;
  }

  {
    std::lock_guard<std::mutex> lock(power_lock_);
    while (suspend_in_progress_) {
      power_cv_.wait(power_lock_);
    }

    if (power_down && controller_.HasProgrammedCryptoKeys()) {
      fdf::info("Inline encryption keys are programmed; using Sleep instead of PowerDown suspend");
      power_down = false;
    }
    const UfsPowerMode locked_target_mode =
        power_down ? UfsPowerMode::kPowerDown : UfsPowerMode::kSleep;
    const scsi::PowerCondition locked_target_condition =
        GetPowerModeInfo(locked_target_mode).power_condition;
    const LinkState locked_target_link = GetPowerModeInfo(locked_target_mode).link_state;

    // Wake from runtime Sleep first so START STOP UNIT (kStandby) can be sent for PowerDown.
    if (power_down && runtime_sleeping_.load(std::memory_order_acquire)) {
      if (zx::result<> wake = ExitRuntimeSleepLocked(/*schedule_idle_timers=*/false);
          wake.is_error()) {
        if (!controller_.IsPhyActive()) {
          // PHY failed to reach ACTIVE: record system Sleep without touching UFSHCI registers or
          // voting POWER_DOWN so I/O stays parked until the next ResumePower() votes ACTIVE.
          runtime_sleeping_.store(false, std::memory_order_release);
          properties_.runtime_sleeping.Set(false);
          system_suspended_ = true;
          properties_.power_suspended.Set(true);
          return wake.take_error();
        }
        // Waking from runtime Sleep failed; force-stop the controller and power down the PHY so
        // system_suspended_ and UfsPowerMode::kPowerDown are recorded consistently for the next
        // ResumePower().
        std::scoped_lock admin_lock(controller_.GetTransferRequestProcessor().admin_slot_lock());
        std::ignore = controller_.StopHostControllerForPowerDown();
        std::ignore = controller_.Notify(NotifyEvent::kPostSuspend, 0);
        current_link_state_ = LinkState::kOff;
        current_power_mode_ = UfsPowerMode::kPowerDown;
        current_power_condition_ = GetPowerModeInfo(UfsPowerMode::kPowerDown).power_condition;
        system_suspended_ = true;
        runtime_sleeping_.store(false, std::memory_order_release);
        properties_.runtime_sleeping.Set(false);
        properties_.power_suspended.Set(true);
        properties_.b_current_power_mode.Set(std::to_underlying(current_power_mode_));
        properties_.power_condition.Set(std::to_underlying(current_power_condition_));
        properties_.link_state.Set(std::to_underlying(current_link_state_));
        return wake.take_error();
      }
    }

    const bool already_at_target = current_power_mode_ == locked_target_mode &&
                                   current_power_condition_ == locked_target_condition &&
                                   current_link_state_ == locked_target_link;
    if (already_at_target) {
      runtime_sleeping_.store(false, std::memory_order_release);
      properties_.runtime_sleeping.Set(false);
      system_suspended_ = true;
      properties_.power_suspended.Set(true);
      properties_.b_current_power_mode.Set(std::to_underlying(current_power_mode_));
      properties_.power_condition.Set(std::to_underlying(current_power_condition_));
      properties_.link_state.Set(std::to_underlying(current_link_state_));
      return zx::ok();
    }

    if (current_power_mode_ != UfsPowerMode::kActive ||
        current_power_condition_ != scsi::PowerCondition::kActive ||
        current_link_state_ != LinkState::kActive) {
      return zx::error(ZX_ERR_BAD_STATE);
    }

    // From here on IsResumed() reports false, which keeps the I/O worker and the exception-event
    // handler quiet while the device is being reconfigured below.
    suspend_in_progress_ = true;
  }

  // Drain in-flight requests before issuing START STOP UNIT or stopping the host controller.
  // The gate and the drain share the request processor's slot lock, so once this returns nothing
  // but admin UPIUs can be submitted until ResumePower() re-opens it. This must happen outside
  // power_lock_ because the I/O worker, which completes the in-flight commands, may be blocked in
  // IsResumed().
  zx::result<> result = req_processor_.BlockSlotAllocation(suspend_io_drain_timeout_);

  std::lock_guard<std::mutex> lock(power_lock_);
  if (power_down && controller_.HasProgrammedCryptoKeys()) {
    fdf::info("Inline encryption keys are programmed; using Sleep instead of PowerDown suspend");
    power_down = false;
  }
  const UfsPowerMode final_target_power_mode =
      power_down ? UfsPowerMode::kPowerDown : UfsPowerMode::kSleep;
  SuspendProgress progress;
  if (result.is_error()) {
    fdf::error("Refusing to suspend with in-flight I/O: {}", result);
  } else {
    result = SuspendPowerLocked(power_down, final_target_power_mode, progress);
  }

  // Finish the attempt in the same lock scope. If it failed before the new power state was recorded
  // the device is still Active, so undo the device-side preparation (background ops /
  // auto-hibernate off; ResumePower() would otherwise return early without re-enabling them) and
  // re-open the I/O path. Doing all of this before suspend_in_progress_ is cleared means nobody
  // observes IsResumed() == true until the device is back in its pre-suspend configuration. On
  // success the slot gate stays closed until ResumePower().
  if (!progress.suspended) {
    if (progress.auto_hibernate_disabled) {
      if (zx::result<> ah8 = controller_.ConfigureAutoHibernate(); ah8.is_error()) {
        fdf::warn("Failed to re-enable auto-hibernate after failed suspend: {}", ah8);
      }
    }
    if (progress.background_op_disabled) {
      if (zx::result<> bkops = EnableBackgroundOp(); bkops.is_error()) {
        fdf::warn("Failed to re-enable background operations after failed suspend: {}", bkops);
      }
    }
  }
  suspend_in_progress_ = false;
  power_cv_.notify_all();
  if (!progress.suspended) {
    req_processor_.UnblockSlotAllocation();
    // Only posts to the I/O worker; it re-checks IsResumed() once this lock is released.
    controller_.TriggerIoWork();
  }
  return result;
}

// Device/link side of the suspend, run with power_lock_ held once the I/O path is closed. Reports
// through |progress| what has been done so that SuspendPower() can undo it if this fails before
// the new power state is recorded.
zx::result<> DeviceManager::SuspendPowerLocked(bool power_down, UfsPowerMode target_power_mode,
                                               SuspendProgress &progress) {
  const scsi::PowerCondition target_power_condition =
      GetPowerModeInfo(target_power_mode).power_condition;
  const LinkState target_link_state = GetPowerModeInfo(target_power_mode).link_state;

  if (zx::result<> result = controller_.DisableAutoHibernate(); result.is_error()) {
    return result.take_error();
  }
  progress.auto_hibernate_disabled = true;

  // Disable background operations before the device leaves Active to prevent auto-bkops from
  // racing with power mode transitions.
  // TODO(https://fxbug.dev/42075643): Re-enable BKOPS on resume only when bBackgroundOpStatus
  // indicates performance impact to avoid unnecessary background write amplification.
  if (zx::result<> result = DisableBackgroundOp(/*enable_urgent_bkops_exception=*/false);
      result.is_error()) {
    return result.take_error();
  }
  progress.background_op_disabled = true;

  if (zx::result<> result = controller_.Notify(NotifyEvent::kPreSuspend, 0); result.is_error()) {
    return result.take_error();
  }

  if (zx::result<> result = SetPowerCondition(target_power_condition); result.is_error()) {
    return result.take_error();
  }

  DmeHibernateEnterCommand dme_hibernate_enter_command(controller_);
  if (auto result = dme_hibernate_enter_command.SendCommand(); result.is_error()) {
    properties_.auto_hibern8_error_count.Add(1);
    controller_.DumpErrorRegisters();
    // Restore Active power condition to match the state expected by the I/O path before reporting
    // the failed suspend to Power Broker.
    if (zx::result<> active = SetPowerCondition(scsi::PowerCondition::kActive); active.is_error()) {
      fdf::error("Failed to restore Active power condition after hibernate-enter failure: {}",
                 active);
    }
    return result.take_error();
  }
  // Account the Hibern8 residency reported to the PowerStats HAL. Like the Linux UFS driver's
  // Hibern8 accounting, which only runs around software (DME_HIBERNATE_ENTER/EXIT)
  // Hibern8, only the software Hibern8 entered here and in EnterRuntimeSleep() is counted.
  // Between I/O bursts the link enters Hibern8 through Auto-Hibern8 (AHIT), which is deliberately
  // not accounted: tracking it would need the UHES/UHXS interrupts, costing about two extra
  // interrupts (and CPU wake-ups) per idle period and hurting idle power. The period ends in
  // ResumePower() or, for PowerDown, when StopHostControllerForPowerDown() resets the link.
  controller_.GetHibernateStats().RecordEnter();

  zx_status_t power_down_status = ZX_OK;
  if (!power_down) {
    if (zx::result<> result = controller_.Notify(NotifyEvent::kEnterSleep, 0); result.is_error()) {
      fdf::warn("Platform EnterSleep notification failed on Sleep suspend: {}", result);
    }
  } else {
    // Block new admin UPIUs (RPMB, fuchsia.hardware.ufs, exception-event worker) for the rest of
    // the sequence; TransferRequestProcessor::SendRequestUpiu() checks IsHardwarePoweredOff()
    // under this lock, so once it is set below nothing can reach the registers.
    std::lock_guard<std::mutex> admin_lock(
        controller_.GetTransferRequestProcessor().admin_slot_lock());

    // Stop the host controller and mark the register space as powered off (under uic_lock(), so
    // that any UIC command / key-slot write already in progress completes first).
    power_down_status = controller_.StopHostControllerForPowerDown();
    if (zx::result<> result = controller_.Notify(NotifyEvent::kPostSuspend, 0); result.is_error()) {
      fdf::error("PHY power-down failed after stopping the host controller: {}", result);
      if (power_down_status == ZX_OK) {
        power_down_status = result.status_value();
      }
    }
  }

  // Once the host controller has been stopped there is no way back short of a full
  // re-initialization, so a PowerDown failure is still recorded as PowerDown (and reported to Power
  // Broker); the next "on" then takes the ReinitAfterPowerDown() path.
  current_link_state_ = target_link_state;
  current_power_mode_ = target_power_mode;
  current_power_condition_ = target_power_condition;
  system_suspended_ = true;
  runtime_sleeping_.store(false, std::memory_order_release);
  properties_.runtime_sleeping.Set(false);
  properties_.power_suspended.Set(true);
  properties_.b_current_power_mode.Set(std::to_underlying(current_power_mode_));
  properties_.power_condition.Set(std::to_underlying(current_power_condition_));
  properties_.link_state.Set(std::to_underlying(current_link_state_));
  progress.suspended = true;

  if (power_down_status != ZX_OK) {
    return zx::error(power_down_status);
  }
  fdf::info("Power suspended.");
  return zx::ok();
}

zx::result<> DeviceManager::ResumePower() {
  Ufs::ScopedLinkActive link_active(controller_);
  const UfsPowerMode target_power_mode = UfsPowerMode::kActive;
  const scsi::PowerCondition target_power_condition =
      GetPowerModeInfo(target_power_mode).power_condition;
  const LinkState target_link_state = GetPowerModeInfo(target_power_mode).link_state;

  bool from_power_down = false;
  bool device_only = false;
  {
    std::lock_guard<std::mutex> lock(power_lock_);
    while (suspend_in_progress_) {
      power_cv_.wait(power_lock_);
    }

    if (current_power_mode_ == target_power_mode &&
        current_power_condition_ == target_power_condition &&
        current_link_state_ == target_link_state) {
      system_suspended_ = false;
      runtime_sleeping_.store(false, std::memory_order_release);
      properties_.runtime_sleeping.Set(false);
      properties_.power_suspended.Set(false);
      return zx::ok();
    }

    from_power_down =
        (current_power_mode_ == UfsPowerMode::kPowerDown && current_link_state_ == LinkState::kOff);
    const bool from_sleep = (current_power_mode_ == UfsPowerMode::kSleep &&
                             current_power_condition_ == scsi::PowerCondition::kIdle &&
                             current_link_state_ == LinkState::kHibernate);
    // Left behind by SuspendPower() when hibernate-enter failed and the device could not be
    // brought back to Active either: the link is still up, only START STOP UNIT needs re-issuing.
    device_only = (current_power_mode_ == UfsPowerMode::kActive &&
                   current_link_state_ == LinkState::kActive &&
                   current_power_condition_ != target_power_condition);
    if (!from_power_down && !from_sleep && !device_only) {
      return zx::error(ZX_ERR_BAD_STATE);
    }
  }

  const zx::time resume_start = zx::clock::get_monotonic();
  if (from_power_down) {
    // Recover from failed link startup or device init after PowerDown with a full controller reset.
    const bool power_cycle_phy = controller_.SupportsPowerDownSuspend();
    zx::result<> reinit_result = zx::ok();
    for (int attempt = 1; attempt <= kMaxPowerDownResumeAttempts; ++attempt) {
      zx::result<> phy_resume =
          power_cycle_phy ? controller_.Notify(NotifyEvent::kPreResume, 0) : zx::ok();
      if (phy_resume.is_error()) {
        fdf::error("PHY resume failed (attempt {}/{}): {}", attempt, kMaxPowerDownResumeAttempts,
                   phy_resume);
        reinit_result = phy_resume;
      } else {
        // The UFSHCI power domains/clocks are back; registers may be accessed again.
        controller_.SetHardwarePoweredOff(false);
        // Execute ReinitAfterPowerDown() outside power_lock_ because SendLinkStartUp() acquires
        // power_lock_ and admin UPIUs trigger ProcessIo() on the IO worker thread.
        // current_power_mode_ remains kPowerDown until reinit completes, so IsResumed() stays
        // false.
        reinit_result = controller_.ReinitAfterPowerDown();
        if (reinit_result.is_ok()) {
          // When bInitPowerMode == 0x01 (UFS 4.0 section 7.1.6, Table 7.2 and section 14.1.4.2,
          // Table 14.4; devices with bInitPowerMode == 0x00 enter UFS-Sleep instead), the device
          // finishes power-on and fDeviceInit in Active mode, and ClearUnitAttentions() has
          // already verified W-LUN readiness.
          break;
        }
        fdf::error("Re-initialization after PowerDown failed (attempt {}/{}): {}", attempt,
                   kMaxPowerDownResumeAttempts, reinit_result);
        // Stop the host controller (as SuspendPower() does, under admin_slot_lock() so that no
        // admin UPIU slips in between the IsHardwarePoweredOff() check and the doorbell write) and
        // make sure nothing touches it while the PHY is powered down again.
        std::lock_guard<std::mutex> admin_lock(
            controller_.GetTransferRequestProcessor().admin_slot_lock());
        controller_.StopHostControllerForPowerDown();
      }
      // Power the PHY and device back down so that their state matches the PowerDown state we
      // keep recording (whether we retry or give up). Errors are logged by the PHY driver.
      if (power_cycle_phy) {
        if (zx::result<> result = controller_.Notify(NotifyEvent::kPostSuspend, 0);
            result.is_error()) {
          fdf::warn("PHY power-down after failed resume attempt failed: {}", result);
        }
      }
      // SendLinkStartUp() records LinkState::kActive as soon as DME_LINKSTARTUP succeeds. The link
      // is down again now that the controller is stopped, so restore the PowerDown state;
      // otherwise the next ResumePower() would not recognise the PowerDown state and fail with
      // ZX_ERR_BAD_STATE.
      std::lock_guard<std::mutex> lock(power_lock_);
      current_link_state_ = LinkState::kOff;
      current_power_mode_ = UfsPowerMode::kPowerDown;
      current_power_condition_ = GetPowerModeInfo(UfsPowerMode::kPowerDown).power_condition;
      properties_.b_current_power_mode.Set(std::to_underlying(current_power_mode_));
      properties_.power_condition.Set(std::to_underlying(current_power_condition_));
      properties_.link_state.Set(std::to_underlying(current_link_state_));
    }
    if (reinit_result.is_error()) {
      // current_* describe PowerDown again; the next "on" retries from the top of this loop.
      return reinit_result.take_error();
    }
  }

  std::lock_guard<std::mutex> lock(power_lock_);
  const bool link_in_hibernate = !from_power_down && !device_only;
  if (link_in_hibernate) {
    if (zx::result<> result = controller_.Notify(NotifyEvent::kExitSleep, 0); result.is_error()) {
      fdf::warn("Platform ExitSleep notification failed on Sleep resume: {}", result);
      if (!controller_.IsPhyActive()) {
        // Per fuchsia.hardware.ufs.phy/UfsPhy.SetPowerState, UFSHCI registers and
        // DME_HIBERNATE_EXIT must not be accessed until SetPowerState(ACTIVE) succeeds.
        return result.take_error();
      }
    }
    DmeHibernateExitCommand dme_hibernate_exit_command(controller_);
    if (auto result = dme_hibernate_exit_command.SendCommand(); result.is_error()) {
      properties_.auto_hibern8_error_count.Add(1);
      controller_.DumpErrorRegisters();
      return result.take_error();
    }
    // See SuspendPowerLocked().
    controller_.GetHibernateStats().RecordExit();
    current_link_state_ = target_link_state;
    current_power_mode_ = target_power_mode;
    properties_.link_state.Set(std::to_underlying(current_link_state_));
    properties_.b_current_power_mode.Set(std::to_underlying(current_power_mode_));
  }

  // (The PowerDown path already issued START STOP UNIT inside its retry loop.)
  if (!from_power_down) {
    if (zx::result<> result = SetPowerCondition(target_power_condition); result.is_error()) {
      return result.take_error();
    }
  }

  current_link_state_ = target_link_state;
  current_power_mode_ = target_power_mode;
  current_power_condition_ = target_power_condition;
  system_suspended_ = false;
  runtime_sleeping_.store(false, std::memory_order_release);
  properties_.runtime_sleeping.Set(false);
  properties_.power_suspended.Set(false);
  properties_.b_current_power_mode.Set(std::to_underlying(current_power_mode_));
  properties_.power_condition.Set(std::to_underlying(current_power_condition_));
  properties_.link_state.Set(std::to_underlying(current_link_state_));

  // From here on the device is Active and usable for I/O, so re-open the slot gate closed by
  // SuspendPower() (the caller posts TriggerIoWork() once we return); the remaining steps are
  // optimisations (platform hook, background ops, auto-hibernate) whose failure should not be
  // reported as a failed resume.
  req_processor_.UnblockSlotAllocation();

  if (zx::result<> result = controller_.Notify(NotifyEvent::kPostResume, 0); result.is_error()) {
    fdf::warn("PostResume callback failed: {}", result);
  }

  // TODO(https://fxbug.dev/42075643): We should only perform background operations in the power
  // suspended state.
  if (zx::result<> result = EnableBackgroundOp(); result.is_error()) {
    fdf::warn("Failed to re-enable background operations after resume: {}", result);
  }

  if (zx::result<> result = controller_.ConfigureAutoHibernate(); result.is_error()) {
    fdf::warn("Failed to re-enable auto-hibernate after resume: {}", result);
  }

  fdf::info("Power resumed in {} usec.", (zx::clock::get_monotonic() - resume_start).to_usecs());
  return zx::ok();
}

zx::result<> DeviceManager::EnterRuntimeSleep() {
  if (controller_.GetPendingCommandsCount() > 0 || req_processor_.HasAllocatedSlots()) {
    return zx::ok();
  }

  // Hold the link active for the whole sequence; if we return early while Auto-Hibern8 is still
  // enabled, releasing this guard re-arms the idle timers automatically.
  Ufs::ScopedLinkActive link_active(controller_);

  {
    std::scoped_lock lock(power_lock_);
    if (current_power_mode_ != UfsPowerMode::kActive ||
        current_power_condition_ != scsi::PowerCondition::kActive ||
        current_link_state_ != LinkState::kActive || system_suspended_ || suspend_in_progress_ ||
        runtime_sleeping_.load(std::memory_order_acquire)) {
      return zx::ok();
    }
    suspend_in_progress_ = true;
    runtime_sleep_in_progress_.store(true, std::memory_order_release);
  }

  bool in_progress_locked = true;
  auto clear_in_progress_unlocked = [this, &in_progress_locked] {
    if (in_progress_locked) {
      {
        std::scoped_lock lock(power_lock_);
        runtime_sleep_in_progress_.store(false, std::memory_order_release);
        suspend_in_progress_ = false;
        power_cv_.notify_all();
        in_progress_locked = false;
      }
      // ProcessIo() may have seen !IsResumed() while suspend_in_progress_ was set and deferred
      // pending_commands_ to ScheduleRuntimeWake(), which becomes a no-op once this sleep attempt
      // aborts; re-kick the I/O worker now that IsResumed() is true again.
      if (controller_.GetPendingCommandsCount() > 0) {
        controller_.TriggerIoWork();
      }
    }
  };
  auto defer_clear = fit::defer([&clear_in_progress_unlocked] { clear_in_progress_unlocked(); });

  // Hold off runtime Sleep while background operations are at least performance-impacting.
  {
    zx::result<BackgroundOpStatus> status = GetBackgroundOpStatus();
    if (status.is_error()) {
      fdf::warn("Failed to check background operation status before runtime sleep: {}", status);
    } else if (status.value() >= BackgroundOpStatus::kRequiredPerformanceImpact) {
      if (zx::result<> bkops = EnableBackgroundOp(); bkops.is_error()) {
        fdf::warn("Failed to enable background operations during urgent BKOPS hold-off: {}", bkops);
      }
      clear_in_progress_unlocked();
      return zx::ok();
    }
  }

  // Hold off runtime Sleep while a WriteBooster buffer flush is needed.
  if (is_write_booster_enabled_) {
    zx::result<WriteBoosterFlushState> flush = QueryWriteBoosterFlushState();
    if (flush.is_error()) {
      fdf::warn("Failed to check WriteBooster flush status before runtime sleep: {}", flush);
    } else {
      switch (flush.value()) {
        case WriteBoosterFlushState::kLifetimeExhausted:
          if (zx::result<> disable = DisableWriteBooster(); disable.is_error()) {
            fdf::warn("Failed to disable WriteBooster after lifetime exhaustion: {}", disable);
          }
          break;
        case WriteBoosterFlushState::kNeeded:
          if (zx::result<> res = SetWriteBoosterBufferFlush(true); res.is_error()) {
            fdf::warn("Failed to enable the WriteBooster buffer flush: {}", res);
          }
          clear_in_progress_unlocked();
          return zx::ok();
        case WriteBoosterFlushState::kNotNeeded:
          if (zx::result<> res = SetWriteBoosterBufferFlush(false); res.is_error()) {
            fdf::warn("Failed to disable the WriteBooster buffer flush: {}", res);
          }
          break;
      }
    }
  }

  zx::result<> block_res = req_processor_.BlockSlotAllocation(zx::msec(100));

  {
    std::scoped_lock lock(power_lock_);
    in_progress_locked = false;
    auto clear_in_progress = fit::defer([this] TA_NO_THREAD_SAFETY_ANALYSIS {
      runtime_sleep_in_progress_.store(false, std::memory_order_release);
      suspend_in_progress_ = false;
      power_cv_.notify_all();
    });

    auto unblock_and_kick_io = [this] {
      req_processor_.UnblockSlotAllocation();
      if (controller_.GetPendingCommandsCount() > 0) {
        controller_.TriggerIoWork();
      }
    };

    if (block_res.is_error()) {
      unblock_and_kick_io();
      return zx::ok();
    }

    // BlockSlotAllocation() drained the slots that were already allocated, but block I/O that
    // arrived since the idle check at the top is parked in Ufs::pending_commands_ by the closed
    // gate (ProcessIoSubmissions() re-queues on ZX_ERR_BAD_STATE). Abort the attempt rather than
    // sleep and immediately schedule a wake for it.
    if (controller_.GetPendingCommandsCount() > 0) {
      unblock_and_kick_io();
      return zx::ok();
    }

    if (current_power_mode_ != UfsPowerMode::kActive ||
        current_power_condition_ != scsi::PowerCondition::kActive ||
        current_link_state_ != LinkState::kActive || system_suspended_) {
      unblock_and_kick_io();
      return zx::ok();
    }

    const zx::time sleep_start = zx::clock::get_monotonic();
    if (zx::result<> result = controller_.DisableAutoHibernate(); result.is_error()) {
      unblock_and_kick_io();
      return result.take_error();
    }

    if (zx::result<> result = DisableBackgroundOp(/*enable_urgent_bkops_exception=*/false);
        result.is_error()) {
      std::ignore = controller_.ConfigureAutoHibernate();
      unblock_and_kick_io();
      return result.take_error();
    }

    if (zx::result<> result = SetPowerCondition(scsi::PowerCondition::kIdle); result.is_error()) {
      std::ignore = controller_.ConfigureAutoHibernate();
      std::ignore = EnableBackgroundOp();
      unblock_and_kick_io();
      return result.take_error();
    }

    DmeHibernateEnterCommand dme_hibernate_enter_command(controller_);
    if (auto result = dme_hibernate_enter_command.SendCommand(); result.is_error()) {
      properties_.auto_hibern8_error_count.Add(1);
      controller_.DumpErrorRegisters();
      if (zx::result<> active = SetPowerCondition(scsi::PowerCondition::kActive);
          active.is_error()) {
        fdf::error(
            "Failed to restore Active power condition after runtime sleep "
            "hibernate-enter failure: {}",
            active);
      }
      if (zx::result<> ah8 = controller_.ConfigureAutoHibernate(); ah8.is_error()) {
        fdf::warn("Failed to re-enable auto-hibernate after failed runtime sleep: {}", ah8);
      }
      if (zx::result<> bkops = EnableBackgroundOp(); bkops.is_error()) {
        fdf::warn("Failed to re-enable background operations after failed runtime sleep: {}",
                  bkops);
      }
      unblock_and_kick_io();
      return result.take_error();
    }
    // Software Hibern8, accounted as in SuspendPowerLocked(). The period ends in
    // ExitRuntimeSleepLocked(), or carries over into a Sleep system suspend that adopts this state.
    controller_.GetHibernateStats().RecordEnter();

    if (zx::result<> result = controller_.Notify(NotifyEvent::kEnterSleep, 0); result.is_error()) {
      fdf::warn("EnterSleep platform notification failed on runtime sleep entry: {}", result);
    }

    current_link_state_ = LinkState::kHibernate;
    current_power_mode_ = UfsPowerMode::kSleep;
    current_power_condition_ = scsi::PowerCondition::kIdle;
    runtime_sleeping_.store(true, std::memory_order_release);
    properties_.runtime_sleeping.Set(true);
    properties_.runtime_sleep_count.Add(1);
    properties_.runtime_sleep_enter_latency_us.Insert(
        (zx::clock::get_monotonic() - sleep_start).to_usecs());
    properties_.b_current_power_mode.Set(std::to_underlying(current_power_mode_));
    properties_.power_condition.Set(std::to_underlying(current_power_condition_));
    properties_.link_state.Set(std::to_underlying(current_link_state_));
  }

  // If a new I/O command was queued while EnterRuntimeSleep() was in progress, wake back up.
  if (controller_.GetPendingCommandsCount() > 0) {
    controller_.ScheduleRuntimeWake();
  }
  return zx::ok();
}

zx::result<> DeviceManager::ExitRuntimeSleep() {
  Ufs::ScopedLinkActive link_active(controller_);
  zx::result<> result = zx::ok();
  {
    std::scoped_lock lock(power_lock_);
    while (suspend_in_progress_) {
      power_cv_.wait(power_lock_);
    }
    result = ExitRuntimeSleepLocked(/*schedule_idle_timers=*/true);
  }
  if (result.is_ok() && controller_.GetPendingCommandsCount() > 0) {
    controller_.TriggerIoWork();
  }
  return result;
}

zx::result<> DeviceManager::ExitRuntimeSleepLocked(bool schedule_idle_timers) {
  if (!runtime_sleeping_.load(std::memory_order_acquire)) {
    return zx::ok();
  }

  const zx::time wake_start = zx::clock::get_monotonic();
  if (current_link_state_ != LinkState::kActive) {
    if (zx::result<> result = controller_.Notify(NotifyEvent::kExitSleep, 0); result.is_error()) {
      fdf::warn("ExitSleep platform notification failed on runtime wake: {}", result);
      if (!controller_.IsPhyActive()) {
        // Per fuchsia.hardware.ufs.phy/UfsPhy.SetPowerState, UFSHCI registers and
        // DME_HIBERNATE_EXIT must not be accessed until SetPowerState(ACTIVE) succeeds.
        return result.take_error();
      }
    }

    DmeHibernateExitCommand dme_hibernate_exit_command(controller_);
    if (auto result = dme_hibernate_exit_command.SendCommand(); result.is_error()) {
      properties_.auto_hibern8_error_count.Add(1);
      controller_.DumpErrorRegisters();
      return result.take_error();
    }
    // See EnterRuntimeSleep().
    controller_.GetHibernateStats().RecordExit();

    current_link_state_ = LinkState::kActive;
    properties_.link_state.Set(std::to_underlying(current_link_state_));
  }

  if (zx::result<> result = SetPowerCondition(scsi::PowerCondition::kActive); result.is_error()) {
    return result.take_error();
  }

  current_power_mode_ = UfsPowerMode::kActive;
  current_power_condition_ = scsi::PowerCondition::kActive;
  runtime_sleeping_.store(false, std::memory_order_release);
  properties_.runtime_sleeping.Set(false);
  properties_.b_current_power_mode.Set(std::to_underlying(current_power_mode_));
  properties_.power_condition.Set(std::to_underlying(current_power_condition_));
  properties_.runtime_sleep_wake_latency_us.Insert(
      (zx::clock::get_monotonic() - wake_start).to_usecs());

  if (schedule_idle_timers) {
    if (zx::result<> result = EnableBackgroundOp(); result.is_error()) {
      fdf::warn("Failed to re-enable background operations after runtime wake: {}", result);
    }
    if (zx::result<> result = controller_.ConfigureAutoHibernate(); result.is_error()) {
      fdf::warn("Failed to re-enable auto-hibernate after runtime wake: {}", result);
    }
    req_processor_.UnblockSlotAllocation();
    if (controller_.GetPendingCommandsCount() == 0) {
      controller_.ScheduleRuntimeIdleTimers();
    }
  }
  return zx::ok();
}

void DeviceManager::SetCurrentPowerMode(UfsPowerMode power_mode) {
  std::scoped_lock lock(power_lock_);
  current_power_mode_ = power_mode;
  current_power_condition_ = GetPowerModeInfo(power_mode).power_condition;
  current_link_state_ = GetPowerModeInfo(power_mode).link_state;
  runtime_sleeping_.store(false, std::memory_order_release);
  properties_.runtime_sleeping.Set(false);
  properties_.b_current_power_mode.Set(std::to_underlying(current_power_mode_));
  properties_.power_condition.Set(std::to_underlying(current_power_condition_));
  properties_.link_state.Set(std::to_underlying(current_link_state_));
}

zx::result<> DeviceManager::InitUfsPowerMode(inspect::Node &controller_node,
                                             inspect::Node &attributes_node) {
  // NOTE: ReadAttribute and WriteAttribute issue synchronous query UPIU commands across the bus.
  // We MUST execute bus I/O outside power_lock_ to avoid deadlocking with concurrent IO/dispatcher
  // threads (e.g. ProcessIo) that acquire power_lock_ while checking power state.
  // Thread safety and serialization for bus I/O are guaranteed by admin_slot_lock_ in
  // TransferRequestProcessor, so executing attribute queries outside power_lock_ carries no risk
  // of conflicting I/O.
  zx::result<uint32_t> power_mode = ReadAttribute(Attributes::bCurrentPowerMode);
  if (power_mode.is_error()) {
    return power_mode.take_error();
  }
  UfsPowerMode target_power_mode = static_cast<UfsPowerMode>(power_mode.value());
  if (target_power_mode != UfsPowerMode::kActive) {
    fdf::error("Initial power mode is not active: 0x{:x}", static_cast<uint8_t>(target_power_mode));
    return zx::error(ZX_ERR_BAD_STATE);
  }
  fdf::debug("bCurrentPowerMode 0x{:x}", power_mode.value());

  // Write active ICC level outside power_lock_ for the same anti-deadlock reason.
  // TODO(https://fxbug.dev/42075643): Calculate and set the maximum ICC level. Currently, this
  // value is temporarily set to 0x0F, which is the highest active ICC level.
  if (device_descriptor_.bInitActiveICCLevel != kHighestActiveIcclevel) {
    if (auto result = WriteAttribute(Attributes::bActiveIccLevel, kHighestActiveIcclevel);
        result.is_error()) {
      return result.take_error();
    }
  }

  // Acquire power_lock_ only for the immediate, non-blocking in-memory state update.
  std::lock_guard<std::mutex> lock(power_lock_);
  current_power_mode_ = target_power_mode;
  current_power_condition_ = GetPowerModeInfo(current_power_mode_).power_condition;
  current_link_state_ = GetPowerModeInfo(current_power_mode_).link_state;

  properties_.b_current_power_mode =
      attributes_node.CreateUint("bCurrentPowerMode", static_cast<uint8_t>(current_power_mode_));
  properties_.b_active_icc_level =
      attributes_node.CreateUint("bActiveICCLevel", kHighestActiveIcclevel);
  properties_.power_condition =
      controller_node.CreateUint("PowerCondition", static_cast<uint8_t>(current_power_condition_));
  properties_.link_state =
      controller_node.CreateUint("LinkState", static_cast<uint8_t>(current_link_state_));

  return zx::ok();
}

}  // namespace ufs
