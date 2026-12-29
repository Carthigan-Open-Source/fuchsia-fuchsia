// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "ndm-ram-driver.h"

#include <stdio.h>
#include <string.h>

#include <algorithm>

namespace {

constexpr uint8_t kWrittenFlag = 1 << 0;
constexpr uint8_t kFailEccFlag = 1 << 1;
constexpr uint8_t kBadBlockFlag = 1 << 2;
constexpr uint8_t kUnsafeEccFlag = 1 << 3;
// Simulated bad block reported to NDM in the current mount, awaiting an NDM control-block commit.
constexpr uint8_t kBadBlockPendingPersistFlag = 1u << 4u;
// Simulated bad block whose mount was interrupted by a power cut before NDM persisted it.
constexpr uint8_t kBadBlockUnpersistedFlag = 1u << 5u;

// Technically, can be used to set / reset more than one flag at a time.
void SetFlag(uint8_t flag, uint8_t* where) { *where = *where | flag; }

void ClearFlag(uint8_t flag, uint8_t* where) { *where = *where & static_cast<uint8_t>(~flag); }

bool IsFlagSet(uint8_t flag, const uint8_t* where) { return (*where & flag) == flag; }

// Returns true when |data| and |spare| represent the final page of an NDM control-block write,
// which commits NDM's running bad-block table to flash (see wr_ctrl_info/wr_ctrl_page in
// ndm_intrnl.c).
bool IsControlBlockCommit(const uint8_t* data, size_t page_size, const uint8_t* spare,
                          size_t spare_size) {
  constexpr size_t kCtrlSigOffset = 1;
  constexpr size_t kCtrlSigSize = 7;
  constexpr char kCtrlSig[] = "NDMTA01";
  constexpr size_t kRegMarkOffset = 15;
  if (spare_size <= kRegMarkOffset || page_size < 8) {
    return false;
  }
  if (spare[kRegMarkOffset] != 0 || memcmp(&spare[kCtrlSigOffset], kCtrlSig, kCtrlSigSize) != 0) {
    return false;
  }
  auto read_u16 = [](const uint8_t* p) -> uint16_t {
    return static_cast<uint16_t>(static_cast<uint32_t>(p[0]) | (static_cast<uint32_t>(p[1]) << 8u));
  };
  uint16_t first = read_u16(data);
  uint16_t second = read_u16(data + 2);
  // Version 2 headers begin with major=2, minor=0 followed by curr_page and last_page.
  // Version 1 headers begin directly with curr_page (>= 1) and last_page (>= 1).
  if (first == 2 && second == 0) {
    uint16_t curr_page = read_u16(data + 4);
    uint16_t last_page = read_u16(data + 6);
    return last_page > 0 && curr_page == last_page;
  }
  return second > 0 && first == second;
}

}  // namespace

bool NdmRamDriver::DoubleSize() {
  ZX_ASSERT(test_options_.use_half_size);

  // This mimics the code of NandDriverImpl::HandleAlternateConfig with the
  // exceptions of not having to confirm the existence of a small device, and
  // leaving final re-initialization to FtlShell::Reattach (controlled by the
  // test code).

  if (!IsNdmDataPresent(options_)) {
    return false;
  }

  if (!SaveBadBlockData()) {
    return false;
  }
  RemoveNdmVolume();

  options_.num_blocks *= 2;
  test_options_.use_half_size = false;
  if (!IsNdmDataPresent(options_)) {
    return false;
  }
  if (!RestoreBadBlockData()) {
    return false;
  }

  return true;
}

const char* NdmRamDriver::Init() {
  size_t num_pages = PagesPerBlock() * options_.num_blocks;
  size_t volume_size = num_pages * (options_.page_size + options_.eb_size);
  volume_ = fbl::Array<uint8_t>(new uint8_t[volume_size], volume_size);
  flags_ = fbl::Array<uint8_t>(new uint8_t[num_pages], num_pages);
  memset(volume_.data(), 0xff, volume_size);
  memset(flags_.data(), 0, num_pages);
  if (test_options_.use_half_size) {
    options_.num_blocks /= 2;
  }

  return nullptr;
}

std::unique_ptr<NdmRamDriver> NdmRamDriver::Clone(const TestOptions& test_options) const {
  auto copy = std::make_unique<NdmRamDriver>(options_, test_options);
  if (!volume_.empty()) {
    copy->volume_ = fbl::Array<uint8_t>(new uint8_t[volume_.size()], volume_.size());
    memcpy(copy->volume_.data(), volume_.data(), volume_.size());
  }
  if (!flags_.empty()) {
    copy->flags_ = fbl::Array<uint8_t>(new uint8_t[flags_.size()], flags_.size());
    memcpy(copy->flags_.data(), flags_.data(), flags_.size());
  }
  copy->num_bad_blocks_ = num_bad_blocks_;
  return copy;
}

const char* NdmRamDriver::Attach(const ftl::Volume* ftl_volume) {
  PromoteUnpersistedBadBlocksAfterPowerFailure();
  const char* error = CreateNdmVolume(ftl_volume, options_, test_options_.save_config_data);
  if (!error) {
    // Follow the logic of the real driver.
    if (test_options_.save_config_data && !volume_data_saved()) {
      if (!WriteVolumeData()) {
        error = "Write volume failed";
      }
    }
  }
  return error;
}

bool NdmRamDriver::Detach() {
  PromoteUnpersistedBadBlocksAfterPowerFailure();
  return RemoveNdmVolume();
}

// Returns kNdmOk, kNdmUncorrectableEcc, kNdmFatalError or kNdmUnsafeEcc.
int NdmRamDriver::NandRead(uint32_t start_page, uint32_t page_count, void* page_buffer,
                           void* oob_buffer) {
  bool unsafe = false;
  uint8_t* data = reinterpret_cast<uint8_t*>(page_buffer);
  uint8_t* spare = reinterpret_cast<uint8_t*>(oob_buffer);
  for (; page_count; page_count--, start_page++) {
    int result = ReadPage(start_page, data, spare);
    if (result == ftl::kNdmUnsafeEcc) {
      unsafe = true;
    } else if (result != ftl::kNdmOk) {
      return result;
    }

    if (data) {
      data += options_.page_size;
    }
    if (spare) {
      spare += options_.eb_size;
    }
  }

  return unsafe ? ftl::kNdmUnsafeEcc : ftl::kNdmOk;
}

// Returns kNdmOk, kNdmError or kNdmFatalError. kNdmError triggers marking the block as bad.
int NdmRamDriver::NandWrite(uint32_t start_page, uint32_t page_count, const void* page_buffer,
                            const void* oob_buffer) {
  const uint8_t* data = reinterpret_cast<const uint8_t*>(page_buffer);
  const uint8_t* spare = reinterpret_cast<const uint8_t*>(oob_buffer);
  ZX_ASSERT(data);
  ZX_ASSERT(spare);
  for (; page_count; page_count--, start_page++) {
    int result = WritePage(start_page, data, spare);
    if (result != ftl::kNdmOk) {
      return result;
    }
    data += options_.page_size;
    spare += options_.eb_size;
  }
  return ftl::kNdmOk;
}

// Returns kNdmOk or kNdmError. kNdmError triggers marking the block as bad.
int NdmRamDriver::NandErase(uint32_t page_num) {
  ZX_ASSERT(page_num < options_.block_size * options_.num_blocks);
  if (operation_callback_) {
    if (int result = operation_callback_(Op::Erase, page_num); result != 0) {
      return result;
    }
  }

  if (power_failure_triggered_) {
    return ftl::kNdmFatalError;
  }

  if (ShouldTriggerPowerFailure()) {
    OnErasePowerFailure(page_num);
    return ftl::kNdmFatalError;
  }

  if (BadBlock(page_num)) {
    if (RetryUnpersistedBadBlock(page_num)) {
      return ftl::kNdmError;
    }
    ZX_ASSERT(false);
  }
  if (SimulateBadBlock(page_num)) {
    return ftl::kNdmError;
  }

  // Reset block data and spare area.
  ZX_ASSERT(page_num % PagesPerBlock() == 0);
  uint32_t end = page_num + PagesPerBlock();
  do {
    memset(MainData(page_num), 0xFF, options_.page_size);
    memset(SpareData(page_num), 0xFF, options_.eb_size);
    SetWritten(page_num, false);
    SetFailEcc(page_num, false);
    SetUnsafeEcc(page_num, false);
  } while (++page_num < end);

  return ftl::kNdmOk;
}

// Returns kTrue, kFalse or kNdmError.
int NdmRamDriver::IsBadBlock(uint32_t page_num) {
  ZX_ASSERT(page_num < options_.block_size * options_.num_blocks);
  ZX_ASSERT(page_num % PagesPerBlock() == 0);

  if (power_failure_triggered_) {
    return ftl::kNdmError;
  }

  // If first byte on first page is not all 0xFF, block is bad.
  // This is a common (although not unique) factory marking used by real NAND
  // chips. This code enables a test to simulate factory-bad blocks.
  if (SpareData(page_num)[0] != 0xFF) {
    SetBadBlock(page_num, true);
    return ftl::kTrue;
  }

  return ftl::kFalse;
}

bool NdmRamDriver::IsEmptyPage(uint32_t page_num, const uint8_t* data, const uint8_t* spare) const {
  ZX_ASSERT(page_num < options_.block_size * options_.num_blocks);
  if (!Written(page_num)) {
    return true;
  }
  return IsEmptyPageImpl(data, options_.page_size, spare, options_.eb_size);
}

int NdmRamDriver::ReadPage(uint32_t page_num, uint8_t* data, uint8_t* spare) {
  ZX_ASSERT(page_num < options_.block_size * options_.num_blocks);
  if (operation_callback_) {
    if (int result = operation_callback_(Op::Read, page_num); result != 0) {
      return result;
    }
  }

  if (power_failure_triggered_) {
    return ftl::kNdmFatalError;
  }

  // Fail ECC if page never written or was failed before.
  if (data && !Written(page_num)) {
    // Reading FF is definitely OK at least for spare data.
    return ftl::kNdmUncorrectableEcc;
  }

  if (FailEcc(page_num)) {
    return ftl::kNdmUncorrectableEcc;
  }

  if (data) {
    // Read page main data.
    memcpy(data, MainData(page_num), options_.page_size);
  }

  if (spare) {
    // Read page main data.
    memcpy(spare, SpareData(page_num), options_.eb_size);
  }

  // Return an occasional kNdmUnsafeEcc.
  if (ecc_error_interval_++ == test_options_.ecc_error_interval || UnsafeEcc(page_num)) {
    ecc_error_interval_ = 0;
    return ftl::kNdmUnsafeEcc;
  }

  return ftl::kNdmOk;
}

int NdmRamDriver::WritePage(uint32_t page_num, const uint8_t* data, const uint8_t* spare) {
  ZX_ASSERT(page_num < options_.block_size * options_.num_blocks);
  if (operation_callback_) {
    if (int result = operation_callback_(Op::Write, page_num); result != 0) {
      return result;
    }
  }

  if (power_failure_triggered_) {
    return ftl::kNdmFatalError;
  }

  if (ShouldTriggerPowerFailure()) {
    OnWritePowerFailure(page_num, data, spare);
    return ftl::kNdmFatalError;
  }

  if (BadBlock(page_num)) {
    if (RetryUnpersistedBadBlock(page_num)) {
      return ftl::kNdmError;
    }
    ZX_ASSERT(false);
  }

  ZX_ASSERT(!Written(page_num));

  if (SimulateBadBlock(page_num)) {
    return ftl::kNdmError;
  }

  // Write data and spare bytes to 'flash'.
  memcpy(MainData(page_num), data, options_.page_size);
  memcpy(SpareData(page_num), spare, options_.eb_size);
  SetWritten(page_num, true);

  if (IsControlBlockCommit(data, options_.page_size, spare, options_.eb_size)) {
    MarkPendingBadBlocksPersisted();
  }

  return ftl::kNdmOk;
}

uint32_t NdmRamDriver::PageSize() const { return options_.page_size; }

uint8_t NdmRamDriver::SpareSize() const { return options_.eb_size; }

bool NdmRamDriver::SimulateBadBlock(uint32_t page_num) {
  if (num_bad_blocks_ < options_.max_bad_blocks && test_options_.bad_block_interval >= 0) {
    bad_block_interval_++;
    if (bad_block_interval_ > test_options_.bad_block_interval) {
      SetBadBlock(page_num, true);
      SetFlag(kBadBlockPendingPersistFlag, &flags_[page_num / PagesPerBlock()]);
      num_bad_blocks_++;
      if (bad_block_interval_ == test_options_.bad_block_interval + test_options_.bad_block_burst) {
        bad_block_interval_ = 0;
      }
      return true;
    }
  }
  return false;
}

bool NdmRamDriver::RetryUnpersistedBadBlock(uint32_t page_num) {
  uint8_t* block_flags = &flags_[page_num / PagesPerBlock()];
  if (IsFlagSet(kBadBlockUnpersistedFlag, block_flags)) {
    ClearFlag(kBadBlockUnpersistedFlag, block_flags);
    SetFlag(kBadBlockPendingPersistFlag, block_flags);
    return true;
  }
  return false;
}

void NdmRamDriver::PromoteUnpersistedBadBlocksAfterPowerFailure() {
  if (!power_failure_during_mount_) {
    return;
  }
  power_failure_during_mount_ = false;
  const size_t num_blocks = std::min<size_t>(options_.num_blocks, flags_.size());
  for (size_t block = 0; block < num_blocks; ++block) {
    if (IsFlagSet(kBadBlockPendingPersistFlag, &flags_[block])) {
      ClearFlag(kBadBlockPendingPersistFlag, &flags_[block]);
      SetFlag(kBadBlockUnpersistedFlag, &flags_[block]);
    }
  }
}

void NdmRamDriver::MarkPendingBadBlocksPersisted() {
  const size_t num_blocks = std::min<size_t>(options_.num_blocks, flags_.size());
  for (size_t block = 0; block < num_blocks; ++block) {
    ClearFlag(kBadBlockPendingPersistFlag, &flags_[block]);
  }
}

uint8_t* NdmRamDriver::MainData(uint32_t page_num) {
  size_t offset = page_num * (options_.page_size + options_.eb_size);
  ZX_ASSERT(offset < volume_.size());
  return &volume_[offset];
}

uint8_t* NdmRamDriver::SpareData(uint32_t page_num) {
  return MainData(page_num) + options_.page_size;
}

bool NdmRamDriver::Written(uint32_t page_num) const {
  return IsFlagSet(kWrittenFlag, &flags_[page_num]);
}

bool NdmRamDriver::FailEcc(uint32_t page_num) const {
  return IsFlagSet(kFailEccFlag, &flags_[page_num]);
}

bool NdmRamDriver::UnsafeEcc(uint32_t page_num) const {
  return IsFlagSet(kUnsafeEccFlag, &flags_[page_num]);
}

bool NdmRamDriver::BadBlock(uint32_t page_num) const {
  return IsFlagSet(kBadBlockFlag, &flags_[page_num / PagesPerBlock()]);
}

bool NdmRamDriver::UnpersistedBadBlock(uint32_t page_num) const {
  return IsFlagSet(kBadBlockUnpersistedFlag, &flags_[page_num / PagesPerBlock()]);
}

void NdmRamDriver::SetWritten(uint32_t page_num, bool value) {
  if (value) {
    SetFlag(kWrittenFlag, &flags_[page_num]);
  } else {
    ClearFlag(kWrittenFlag, &flags_[page_num]);
  }
}

void NdmRamDriver::SetFailEcc(uint32_t page_num, bool value) {
  if (value) {
    SetFlag(kFailEccFlag, &flags_[page_num]);
  } else {
    ClearFlag(kFailEccFlag, &flags_[page_num]);
  }
}

void NdmRamDriver::SetUnsafeEcc(uint32_t page_num, bool value) {
  if (value) {
    SetFlag(kUnsafeEccFlag, &flags_[page_num]);
  } else {
    ClearFlag(kUnsafeEccFlag, &flags_[page_num]);
  }
}

void NdmRamDriver::SetBadBlock(uint32_t page_num, bool value) {
  // It doesn't really matter where the flag is stored.
  uint8_t* block_flags = &flags_[page_num / PagesPerBlock()];
  if (value) {
    SetFlag(kBadBlockFlag, block_flags);
  } else {
    ClearFlag(kBadBlockFlag, block_flags);
    ClearFlag(kBadBlockPendingPersistFlag, block_flags);
    ClearFlag(kBadBlockUnpersistedFlag, block_flags);
  }
}

uint32_t NdmRamDriver::PagesPerBlock() const { return options_.block_size / options_.page_size; }

bool NdmRamDriver::ShouldTriggerPowerFailure() {
  ZX_ASSERT(!power_failure_triggered_);
  if (test_options_.power_failure_delay < 0) {
    return false;
  }
  power_failure_delay_++;
  power_failure_triggered_ = (power_failure_delay_ > test_options_.power_failure_delay);
  if (power_failure_triggered_) {
    power_failure_during_mount_ = true;
  }
  return power_failure_triggered_;
}

void NdmRamDriver::OnWritePowerFailure(uint64_t page_number, const uint8_t* data,
                                       const uint8_t* spare) {
  SetWritten(page_number, true);
  if (test_options_.emulate_half_write_on_power_failure) {
    // Write the first half of the page and oob.
    memcpy(MainData(page_number), data, options_.page_size / 2);
    memcpy(SpareData(page_number), spare, options_.eb_size / 2);
  }
}

void NdmRamDriver::OnErasePowerFailure(uint64_t page_number) {
  for (uint32_t offset = 0; offset < PagesPerBlock(); ++offset) {
    uint64_t page = page_number + offset;
    // If ECC is always calculated, this should not matter.
    memset(MainData(page), 0xFF, options_.page_size);
    memset(SpareData(page), 0xFF, options_.eb_size);
    SetWritten(page, true);
    SetFailEcc(page, false);
    SetUnsafeEcc(page, false);
  }
}
