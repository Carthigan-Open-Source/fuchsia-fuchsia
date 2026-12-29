// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <stdarg.h>
#include <zircon/assert.h>
#include <zircon/compiler.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <algorithm>
#include <cinttypes>
#include <cstdint>
#include <cstdio>
#include <memory>
#include <utility>
#include <vector>

#include <fuzzer/FuzzedDataProvider.h>

#include "src/devices/block/drivers/ftl/tests/ftl-shell.h"
#include "src/devices/block/drivers/ftl/tests/ndm-ram-driver.h"
#include "src/storage/lib/ftl/ftln/logger.h"
#include "src/storage/lib/ftl/ftln/ndm-driver.h"
#include "src/storage/lib/ftl/ftln/volume.h"

constexpr uint32_t kPageSize = 512;
constexpr uint32_t kPagesPerBlock = 16;
constexpr uint32_t kSpareSize = 16;
constexpr uint32_t kMaxConsecutivePageWrites = 20;
constexpr int kMaxPowerCutCycles = 32;

// 32 blocks of 16 512-byte pages (~346 volume pages at 128 mappings per map page) spans multiple
// map pages while keeping snapshot copies, block recycles, and verification fast.
constexpr ftl::VolumeOptions kDefaultOptions = {.num_blocks = 32,
                                                .max_bad_blocks = 2,
                                                .block_size = kPageSize * kPagesPerBlock,
                                                .page_size = kPageSize,
                                                .eb_size = kSpareSize,
                                                .flags = 0};

__PRINTFLIKE(3, 4) void LogToStdout(const char* file, int line, const char* format, ...) {
  va_list args;
  printf("[FTL] ");
  va_start(args, format);
  vprintf(format, args);
  va_end(args);
  printf("\n");
}

// The default FTL/NDM logger use stderr which makes it difficult to see any issues found by the
// fuzzer. Instead we output to stdout, which can be combined with `-close_fd_mask=1` to
// suppress FTL logging while fuzzing the target.
constexpr FtlLogger kStdoutLogger{
    .trace = LogToStdout,
    .debug = LogToStdout,
    .info = LogToStdout,
    .warn = LogToStdout,
    .error = LogToStdout,
};

// Disable injected errors by default, emulate half writes on power cut, and suppress log output.
constexpr TestOptions kBoringTestOptions = {
    .ecc_error_interval = -1,
    .bad_block_interval = -1,
    .bad_block_burst = 0,
    .use_half_size = false,
    .save_config_data = true,
    .power_failure_delay = -1,
    .emulate_half_write_on_power_failure = true,
    .ftl_logger = kStdoutLogger,
};

// Manage and verify consistency for a block device. Needs to call Verify() to update data on mount
// if the volume was previously unmounted without a flush. If Verify() ever returns false, the rest
// of the operations should not be trusted.
class ConsistencyManager {
 public:
  ConsistencyManager(uint32_t num_pages, size_t page_length, uint64_t initial_generation = 0);

  // Call before a write. Fills the buffer with what should be written out, storing similar info
  // locally.
  void UpdatePages(uint32_t first_page, uint32_t num_pages, uint8_t* buffer);

  // Call after successful flush. Confirms expected data range.
  void FlushComplete();

  // Call after mount. Checks the consistency of the volume against the stored data. If the stored
  // data is in a valid range, it will update the range to reflect the current values. If data is
  // invalid this method will ASSERT.
  void Verify(ftl::Volume* volume);

 private:
  struct DataVersion {
    uint64_t generation;
    uint32_t page;
  };

  void UpdatePage(uint32_t page, uint8_t* buffer);

  uint32_t num_pages_;
  size_t page_length_;
  std::vector<uint64_t> current_;
  std::vector<uint64_t> future_;
};

ConsistencyManager::ConsistencyManager(uint32_t num_pages, size_t page_length,
                                       uint64_t initial_generation)
    : num_pages_(num_pages),
      page_length_(page_length),
      current_(num_pages_, initial_generation),
      future_(num_pages_, initial_generation) {
  ZX_ASSERT_MSG(page_length >= sizeof(DataVersion), "Page size is too small for consistency data.");
}

void ConsistencyManager::UpdatePages(uint32_t first_page, uint32_t num_pages, uint8_t* buffer) {
  ZX_ASSERT_MSG(first_page + num_pages - 1 < num_pages_, "Addressed pages exceeds volume.");
  for (uint32_t i = 0; i < num_pages; ++i) {
    UpdatePage(first_page++, &buffer[page_length_ * i]);
  }
}

void ConsistencyManager::UpdatePage(uint32_t page, uint8_t* buffer) {
  DataVersion* version = reinterpret_cast<DataVersion*>(buffer);
  version->page = page;
  version->generation = ++future_[page];
}

void ConsistencyManager::FlushComplete() {
  // Intentional copy. All writes for future state are committed.
  current_ = future_;
}

void ConsistencyManager::Verify(ftl::Volume* volume) {
  auto buffer = std::make_unique<uint8_t[]>(page_length_);
  for (uint32_t i = 0; i < num_pages_; ++i) {
    // If the read failed and something is expected to be there; complain.
    if (volume->Read(i, 1, buffer.get()) != ZX_OK) {
      if (current_[i] == 0) {
        continue;
      }
      ZX_ASSERT_MSG(false, "Failed to read page %u which should have valid data.\n", i);
    }
    DataVersion* version = reinterpret_cast<DataVersion*>(buffer.get());

    ZX_ASSERT_MSG(version->page == i, "Page %u contained data from page %u\n", i, version->page);

    ZX_ASSERT_MSG(version->generation >= current_[i] && version->generation <= future_[i],
                  "Page %u contained generation %" PRIu64 " but expected range [%" PRIu64
                  ", %" PRIu64 "]\n",
                  i, version->generation, current_[i], future_[i]);

    // Passed all checks. Update the internal state to match the volume.
    current_[i] = version->generation;
    future_[i] = version->generation;
  }
}

namespace {

struct BaseFixture {
  std::unique_ptr<NdmRamDriver> driver;
  uint32_t num_pages = 0;
};

// Build a clean, pre-populated volume snapshot once so iterations do not spend time formatting and
// writing every page before entering the fuzzed workload.
const BaseFixture& GetBaseFixture() {
  static const BaseFixture* const kFixture = [] {
    auto driver_owned = std::make_unique<NdmRamDriver>(kDefaultOptions, kBoringTestOptions);
    ZX_ASSERT_MSG(driver_owned->Init() == nullptr, "Failed to init base fixture driver.");
    auto* driver = driver_owned.get();

    FtlShell ftl_shell;
    ZX_ASSERT_MSG(ftl_shell.InitWithDriver(std::move(driver_owned)),
                  "Failed to attach base fixture driver.");

    ftl::VolumeImpl* vol = reinterpret_cast<ftl::VolumeImpl*>(ftl_shell.volume());
    uint8_t buff[kPageSize] = {};
    ConsistencyManager consistency(ftl_shell.num_pages(), kPageSize);

    for (uint32_t i = 0; i < ftl_shell.num_pages(); ++i) {
      consistency.UpdatePages(i, 1, buff);
      zx_status_t res = vol->Write(i, 1, buff);
      ZX_ASSERT_MSG(res == ZX_OK, "Failed fixture write #%u: %d\n", i, res);
    }
    zx_status_t res = vol->Flush();
    ZX_ASSERT_MSG(res == ZX_OK, "Failed to flush fixture: %d\n", res);
    ZX_ASSERT_MSG(vol->ReAttach() == nullptr, "Failed to remount after flush.");

    return new BaseFixture{
        .driver = driver->Clone(kBoringTestOptions),
        .num_pages = ftl_shell.num_pages(),
    };
  }();
  return *kFixture;
}

}  // namespace

extern "C" int LLVMFuzzerTestOneInput(const uint8_t* data, size_t size) {
  const BaseFixture& fixture = GetBaseFixture();
  FuzzedDataProvider provider(data, size);

  // Set up the test fixture.
  TestOptions test_options = kBoringTestOptions;
  if (provider.ConsumeBool()) {
    test_options.ecc_error_interval =
        provider.ConsumeIntegralInRange<int>(static_cast<int>(kDefaultOptions.num_blocks), 500);
  }
  if (provider.ConsumeBool()) {
    test_options.bad_block_interval =
        provider.ConsumeIntegralInRange<int>(static_cast<int>(kPagesPerBlock * 2), 500);
    test_options.bad_block_burst =
        provider.ConsumeIntegralInRange<int>(1, static_cast<int>(kDefaultOptions.max_bad_blocks));
  }

  auto driver_owned = fixture.driver->Clone(test_options);
  auto* driver = driver_owned.get();

  FtlShell ftl_shell;
  ZX_ASSERT_MSG(ftl_shell.InitWithDriver(std::move(driver_owned)),
                "Failed to attach cloned fixture driver.");
  ZX_ASSERT_MSG(ftl_shell.num_pages() == fixture.num_pages,
                "Unexpected page count after attaching snapshot.");

  ftl::VolumeImpl* vol = reinterpret_cast<ftl::VolumeImpl*>(ftl_shell.volume());
  uint8_t buff[kPageSize * kMaxConsecutivePageWrites] = {};
  ConsistencyManager consistency(ftl_shell.num_pages(), kPageSize, /*initial_generation=*/1);

  for (int cycle = 0; cycle < kMaxPowerCutCycles && provider.remaining_bytes() != 0; ++cycle) {
    // Set up for some later failure.
    driver->SetPowerFailureDelay(provider.ConsumeIntegralInRange(0, 500));

    // Mount may fail here due to powercut, that's ok. Just move on.
    if (const char* result = vol->ReAttach(); result == nullptr) {
      int32_t next_flush = 0;
      // Start writing places. Stop when a power cut hits.
      while (true) {
        uint32_t page_num = provider.ConsumeIntegralInRange<uint32_t>(0, ftl_shell.num_pages() - 1);
        uint32_t end_page = std::min(
            ftl_shell.num_pages(),
            page_num + provider.ConsumeIntegralInRange<uint32_t>(1, kMaxConsecutivePageWrites));
        uint32_t length = end_page - page_num;
        consistency.UpdatePages(page_num, length, buff);
        if (zx_status_t res = vol->Write(page_num, static_cast<int>(length), buff); res != ZX_OK) {
          ZX_ASSERT_MSG(driver->power_failure_triggered(),
                        "Write failed without power failure: %d\n", res);
          break;
        }
        if (next_flush-- <= 0) {
          if (zx_status_t res = vol->Flush(); res != ZX_OK) {
            ZX_ASSERT_MSG(driver->power_failure_triggered(),
                          "Flush failed without power failure: %d\n", res);
            break;
          }
          consistency.FlushComplete();
          next_flush = provider.ConsumeIntegralInRange(0, 100);
        }
      }
    } else {
      ZX_ASSERT_MSG(driver->power_failure_triggered(),
                    "ReAttach failed without power failure: %s\n", result);
    }

    // Re-enable power.
    driver->SetPowerFailureDelay(-1);

    // Remount should succeed here (result will be nullptr on success).
    const char* reattach_result = vol->ReAttach();
    ZX_ASSERT_MSG(reattach_result == nullptr, "Failed reattach: %s\n", reattach_result);

    // Check that all data is as expected.
    consistency.Verify(vol);
  }
  return 0;
}
