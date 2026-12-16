// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/ddk/debug.h>
#include <stdint.h>
#include <zircon/types.h>

#include <cmath>

#include <safemath/safe_conversions.h>

#include "src/camera/drivers/bus/aml_mipicsi/aml_mipi.h"
#include "src/camera/drivers/bus/aml_mipicsi/aml_mipi_regs.h"

// NOTE: A lot of magic numbers, they come from vendor
//       source code.

namespace camera {

namespace {

constexpr uint32_t kFrontEnd0Size = 0x400;
constexpr uint32_t kReaderSize = 0x100;
constexpr uint32_t kPixelSize = 0x100;
constexpr uint32_t kAlignSize = 0x200;
constexpr uint32_t kSize1Mb = 0x100000;
constexpr uint32_t kDdrModeSize = 48 * kSize1Mb;

// Alignment, pixel, and reader hardware register fields are 13-bit (max 8191).
constexpr uint32_t kMaxRegDimension = 0x1FFF;
constexpr uint32_t kAlignHBlankPadding = 40;
constexpr uint32_t kAlignVBlankPadding = 60;
constexpr uint32_t kMaxAdapWidth = kMaxRegDimension - kAlignHBlankPadding;
constexpr uint32_t kMaxAdapHeight = kMaxRegDimension - kAlignVBlankPadding;

// Stride registers count 128-bit (16-byte) blocks.
constexpr uint32_t kStrideBlockBytes = 16;
constexpr uint32_t kStrideBlockBits = kStrideBlockBytes * 8;

uint32_t ComputeStrideBlocks(uint32_t width, uint32_t depth) {
  return static_cast<uint32_t>((static_cast<uint64_t>(width) * depth + (kStrideBlockBits - 1)) /
                               kStrideBlockBits);
}

}  // namespace

zx_status_t AmlMipiDevice::ValidateAdapInfo(
    const fuchsia_hardware_mipicsi::wire::MipiAdapInfo& info) {
  if (info.mode != fuchsia_hardware_mipicsi::wire::MipiModes::kDirMode &&
      info.mode != fuchsia_hardware_mipicsi::wire::MipiModes::kDdrMode) {
    zxlogf(ERROR, "%s, unsupported mode.", __func__);
    return ZX_ERR_NOT_SUPPORTED;
  }

  if (!std::isfinite(info.resolution.x) || !std::isfinite(info.resolution.y) ||
      info.resolution.x < 1.0f || info.resolution.y < 1.0f) {
    zxlogf(ERROR, "%s, invalid resolution.", __func__);
    return ZX_ERR_INVALID_ARGS;
  }

  if (info.resolution.x > static_cast<float>(kMaxAdapWidth) ||
      info.resolution.y > static_cast<float>(kMaxAdapHeight)) {
    zxlogf(ERROR, "%s, resolution exceeds hardware limits.", __func__);
    return ZX_ERR_OUT_OF_RANGE;
  }

  uint32_t depth = AdapGetDepth(info);
  if (depth == 0) {
    zxlogf(ERROR, "%s, unsupported format.", __func__);
    return ZX_ERR_INVALID_ARGS;
  }

  if (info.mode == fuchsia_hardware_mipicsi::wire::MipiModes::kDdrMode) {
    uint32_t width = static_cast<uint32_t>(info.resolution.x);
    uint32_t height = static_cast<uint32_t>(info.resolution.y);
    uint64_t stride_bytes =
        static_cast<uint64_t>(ComputeStrideBlocks(width, depth)) * kStrideBlockBytes;
    uint64_t total_size = stride_bytes * height;
    if (total_size > kDdrModeSize) {
      zxlogf(ERROR, "%s, resolution exceeds DDR buffer size.", __func__);
      return ZX_ERR_OUT_OF_RANGE;
    }
  }

  return ZX_OK;
}

uint32_t AmlMipiDevice::AdapGetDepth(const fuchsia_hardware_mipicsi::wire::MipiAdapInfo& info) {
  uint32_t depth = 0;
  switch (info.format) {
    case fuchsia_hardware_mipicsi::wire::MipiImageFormat::kAmRaw6:
      depth = 6;
      break;
    case fuchsia_hardware_mipicsi::wire::MipiImageFormat::kAmRaw7:
      depth = 7;
      break;
    case fuchsia_hardware_mipicsi::wire::MipiImageFormat::kAmRaw8:
      depth = 8;
      break;
    case fuchsia_hardware_mipicsi::wire::MipiImageFormat::kAmRaw10:
      depth = 10;
      break;
    case fuchsia_hardware_mipicsi::wire::MipiImageFormat::kAmRaw12:
      depth = 12;
      break;
    case fuchsia_hardware_mipicsi::wire::MipiImageFormat::kAmRaw14:
      depth = 14;
      break;
    default:
      zxlogf(ERROR, "%s, unsupported data format.", __func__);
      break;
  }
  return depth;
}

zx_status_t AmlMipiDevice::InitBuffer(const fuchsia_hardware_mipicsi::wire::MipiAdapInfo& /*info*/,
                                      size_t size) {
  if (ring_buffer_vmo_.is_valid() && pinned_ring_buffer_.region_count() == 1 &&
      pinned_ring_buffer_.region(0).size >= size) {
    return ZX_OK;
  }
  pinned_ring_buffer_.Unpin();
  // Create a VMO for the ring buffer.
  zx_status_t status =
      zx_vmo_create_contiguous(bti_.get(), size, 0, ring_buffer_vmo_.reset_and_get_address());
  if (status != ZX_OK) {
    zxlogf(ERROR, "%s failed to allocate ring buffer vmo - %d", __func__, status);
    return status;
  }
  // Pin the ring buffer.
  status = pinned_ring_buffer_.Pin(ring_buffer_vmo_, bti_,
                                   ZX_BTI_PERM_READ | ZX_BTI_PERM_WRITE | ZX_BTI_CONTIGUOUS);
  if (status != ZX_OK) {
    zxlogf(ERROR, "%s failed to pin ring buffer vmo - %d", __func__, status);
    return status;
  }
  // Validate the pinned buffer.
  if (pinned_ring_buffer_.region_count() != 1) {
    zxlogf(ERROR, "%s buffer is not contiguous", __func__);
    return ZX_ERR_NO_MEMORY;
  }
  return ZX_OK;
}

/*
 *======================== ADAPTER FRONTEND INTERFACE========================
 * Frontend is the HW block which configures if the data goes
 * to the memory or takes the direct path.
 * Register information 8.1.2 (page 312)
 */

zx_status_t AmlMipiDevice::AdapFrontendInit(
    const fuchsia_hardware_mipicsi::wire::MipiAdapInfo& info) {
  // TODO(braval):    Add support for DOL_MODE
  auto frontend_reg = mipi_adap_mmio_->View(FRONTEND_BASE, kFrontEnd0Size);

  // release from reset
  frontend_reg.Write32(0x0, CSI2_CLK_RESET);
  // enable frontend module clock and disable auto clock gating
  frontend_reg.Write32(0x6, CSI2_CLK_RESET);

  if (info.mode == fuchsia_hardware_mipicsi::wire::MipiModes::kDirMode) {
    if (info.path == fuchsia_hardware_mipicsi::wire::MipiPath::kPath0) {
      // bit[0] 1:enable virtual channel 0
      frontend_reg.Write32(0x001f0001, CSI2_GEN_CTRL0);
    }
  } else if (info.mode == fuchsia_hardware_mipicsi::wire::MipiModes::kDdrMode) {
    if (info.path == fuchsia_hardware_mipicsi::wire::MipiPath::kPath0) {
      frontend_reg.Write32(0x001f0011, CSI2_GEN_CTRL0);
    }
  } else {
    zxlogf(ERROR, "%s, unsupported mode.", __func__);
    return ZX_ERR_NOT_SUPPORTED;
  }

  // applicable only to Raw data, direct MEM path
  frontend_reg.Write32(0xffff0000, CSI2_X_START_END_MEM);
  frontend_reg.Write32(0xffff0000, CSI2_Y_START_END_MEM);

  if (info.mode == fuchsia_hardware_mipicsi::wire::MipiModes::kDdrMode) {
    // config ddr_buf[0] address
    frontend_reg.Write32(static_cast<uint32_t>(pinned_ring_buffer_.region(0).phys_addr),
                         CSI2_DDR_START_PIX);
  } else if (info.mode == fuchsia_hardware_mipicsi::wire::MipiModes::kDolMode) {
    // TODO(braval):    Add support for DOL_MODE.
  }

  // set frame size
  if (info.mode == fuchsia_hardware_mipicsi::wire::MipiModes::kDolMode) {
    zxlogf(ERROR, "%s, unsupported mode.", __func__);
  } else {
    frontend_reg.Write32(0x00000780, CSI2_DDR_STRIDE_PIX);
  }

  // enable vs_rise_isp interrupt & enable ddr_wdone interrupt
  frontend_reg.Write32(0x5, CSI2_INTERRUPT_CTRL_STAT);
  return ZX_OK;
}

void AmlMipiDevice::AdapFrontEndStart(const fuchsia_hardware_mipicsi::wire::MipiAdapInfo& info) {
  auto width = safemath::checked_cast<uint32_t>(info.resolution.x);
  uint32_t depth = AdapGetDepth(info);
  if (!depth) {
    zxlogf(ERROR, "%s, unsupported format ", __func__);
    return;
  }
  auto frontend_reg = mipi_adap_mmio_->View(FRONTEND_BASE, kFrontEnd0Size);

  frontend_reg.SetBits32(1 << 0, CSI2_GEN_CTRL0);
  // This register information is missing in the datasheet.
  // Best assumption is that the unit of values programmed in the register is
  // 128bit.
  uint32_t val = ComputeStrideBlocks(width, depth);
  frontend_reg.ModifyBits32(val, 4, 28, CSI2_DDR_STRIDE_PIX);
}

/*
 *======================== ADAPTER READER INTERFACE==========================
 * Reader is the HW block which is configured to read the data from
 * the memory or direct oath. It also configures for multi-exposures.
 * Register information 8.1.2 (page 322)
 */

zx_status_t AmlMipiDevice::AdapReaderInit(
    const fuchsia_hardware_mipicsi::wire::MipiAdapInfo& info) {
  // TODO(braval):    Add support for DOL_MODE
  auto reader_reg = mipi_adap_mmio_->View(RD_BASE, kReaderSize);

  if (info.mode == fuchsia_hardware_mipicsi::wire::MipiModes::kDirMode) {
    reader_reg.Write32(0x02d00078, MIPI_ADAPT_DDR_RD0_CNTL1);
    reader_reg.Write32(0xb5000005, MIPI_ADAPT_DDR_RD0_CNTL0);
  } else if (info.mode == fuchsia_hardware_mipicsi::wire::MipiModes::kDdrMode) {
    reader_reg.Write32(0x02d00078, MIPI_ADAPT_DDR_RD0_CNTL1);
    // ddr mode config frame address
    reader_reg.Write32(static_cast<uint32_t>(pinned_ring_buffer_.region(0).phys_addr),
                       MIPI_ADAPT_DDR_RD0_CNTL2);
    reader_reg.Write32(0x70000001, MIPI_ADAPT_DDR_RD0_CNTL0);
  } else {
    zxlogf(ERROR, "%s, unsupported mode.", __func__);
    return ZX_ERR_NOT_SUPPORTED;
  }
  return ZX_OK;
}

void AmlMipiDevice::AdapReaderStart(const fuchsia_hardware_mipicsi::wire::MipiAdapInfo& info) {
  auto height = safemath::checked_cast<uint32_t>(info.resolution.y);
  auto width = safemath::checked_cast<uint32_t>(info.resolution.x);
  uint32_t depth = AdapGetDepth(info);
  if (!depth) {
    zxlogf(ERROR, "%s, unsupported format ", __func__);
    return;
  }

  uint32_t val = ComputeStrideBlocks(width, depth);

  auto reader_reg = mipi_adap_mmio_->View(RD_BASE, kReaderSize);

  reader_reg.ModifyBits32(height, 16, 13, MIPI_ADAPT_DDR_RD0_CNTL1);
  reader_reg.ModifyBits32(val, 0, 10, MIPI_ADAPT_DDR_RD0_CNTL1);
  // TODO(braval):    Add support for DOL_MODE

  reader_reg.SetBits32(1 << 0, MIPI_ADAPT_DDR_RD0_CNTL0);
}

/*
 *======================== ADAPTER PIXEL INTERFACE===========================
 * Setting the width to 1280 and default mode to RAW12
 * Register information 8.1.2 (page 330)
 */

zx_status_t AmlMipiDevice::AdapPixelInit(const fuchsia_hardware_mipicsi::wire::MipiAdapInfo& info) {
  // TODO(braval):    Add support for  DOL_MODE
  auto pixel_reg = mipi_adap_mmio_->View(PIXEL_BASE, kPixelSize);

  if (info.mode == fuchsia_hardware_mipicsi::wire::MipiModes::kDirMode) {
    // default width 1280
    pixel_reg.Write32(0x8000a500, MIPI_ADAPT_PIXEL0_CNTL0);
    pixel_reg.Write32(0x80000808, MIPI_ADAPT_PIXEL0_CNTL1);
  } else if (info.mode == fuchsia_hardware_mipicsi::wire::MipiModes::kDdrMode) {
    pixel_reg.Write32(0x0000a500, MIPI_ADAPT_PIXEL0_CNTL0);
    pixel_reg.Write32(0x80000008, MIPI_ADAPT_PIXEL0_CNTL1);
  } else {
    zxlogf(ERROR, "%s, unsupported mode.", __func__);
    return ZX_ERR_NOT_SUPPORTED;
  }
  return ZX_OK;
}

void AmlMipiDevice::AdapPixelStart(const fuchsia_hardware_mipicsi::wire::MipiAdapInfo& info) {
  auto pixel_reg = mipi_adap_mmio_->View(PIXEL_BASE, kPixelSize);

  pixel_reg.ModifyBits32(static_cast<uint32_t>(info.format), 13, 3, MIPI_ADAPT_PIXEL0_CNTL0);
  pixel_reg.ModifyBits32(safemath::checked_cast<uint32_t>(info.resolution.x), 0, 13,
                         MIPI_ADAPT_PIXEL0_CNTL0);

  // TODO(braval):    Add support for DOL_MODE
  pixel_reg.SetBits32(1u << 31, MIPI_ADAPT_PIXEL0_CNTL1);
}

/*
 *======================== ADAPTER ALIGNMENT INTERFACE=======================
 * Register information 8.1.2 (page 333)
 */

zx_status_t AmlMipiDevice::AdapAlignInit(const fuchsia_hardware_mipicsi::wire::MipiAdapInfo& info) {
  // TODO(braval):    Add support for DDR_MODE & DOL_MODE
  auto align_reg = mipi_adap_mmio_->View(ALIGN_BASE, kAlignSize);

  if (info.mode == fuchsia_hardware_mipicsi::wire::MipiModes::kDolMode) {
    zxlogf(ERROR, "%s, unsupported mode.", __func__);
    return ZX_ERR_NOT_SUPPORTED;
  }
  // default width 1280, height 720
  align_reg.Write32(0x02f80528,
                    MIPI_ADAPT_ALIG_CNTL0);              // associate width and height
  align_reg.Write32(0x05000000, MIPI_ADAPT_ALIG_CNTL1);  // associate width
  align_reg.Write32(0x02d00000, MIPI_ADAPT_ALIG_CNTL2);  // associate height

  if (info.mode == fuchsia_hardware_mipicsi::wire::MipiModes::kDirMode) {
    align_reg.Write32(0x00fff011, MIPI_ADAPT_ALIG_CNTL6);
    align_reg.Write32(0xc350c000, MIPI_ADAPT_ALIG_CNTL7);
    align_reg.Write32(0x85231020, MIPI_ADAPT_ALIG_CNTL8);
  } else if (info.mode == fuchsia_hardware_mipicsi::wire::MipiModes::kDdrMode) {
    align_reg.Write32(0x00fff001, MIPI_ADAPT_ALIG_CNTL6);
    align_reg.Write32(0x0, MIPI_ADAPT_ALIG_CNTL7);
    align_reg.Write32(0x80000020, MIPI_ADAPT_ALIG_CNTL8);
  } else {
    zxlogf(ERROR, "%s, unsupported mode.", __func__);
    return ZX_ERR_NOT_SUPPORTED;
  }

  align_reg.Write32(0x00082000, MIPI_ADAPT_IRQ_MASK0);
  return ZX_OK;
}

void AmlMipiDevice::AdapAlignStart(const fuchsia_hardware_mipicsi::wire::MipiAdapInfo& info) {
  auto align_reg = mipi_adap_mmio_->View(ALIGN_BASE, kAlignSize);

  auto width = safemath::checked_cast<uint32_t>(info.resolution.x);
  auto height = safemath::checked_cast<uint32_t>(info.resolution.y);
  uint32_t alig_width = width + kAlignHBlankPadding;    // hblank > 32 cycles
  uint32_t alig_height = height + kAlignVBlankPadding;  // vblank > 48 lines
  uint32_t val = width + 35;                            // width < val < alig_width

  align_reg.ModifyBits32(alig_width, 0, 13, MIPI_ADAPT_ALIG_CNTL0);
  align_reg.ModifyBits32(alig_height, 16, 13, MIPI_ADAPT_ALIG_CNTL0);
  align_reg.ModifyBits32(width, 16, 13, MIPI_ADAPT_ALIG_CNTL1);
  align_reg.ModifyBits32(height, 16, 13, MIPI_ADAPT_ALIG_CNTL2);
  align_reg.ModifyBits32(val, 16, 13, MIPI_ADAPT_ALIG_CNTL8);
  align_reg.ModifyBits32(1, 31, 1, MIPI_ADAPT_ALIG_CNTL8);
}

/*
 *======================== ADAPTER INTERFACE==========================
 */

int AmlMipiDevice::AdapterIrqHandler() {
  zxlogf(TRACE, "%s start", __func__);
  zx_status_t status = ZX_OK;

  while (running_.load()) {
    status = adap_irq_.wait(nullptr);
    if (status != ZX_OK) {
      return status;
    }
  }
  // TODO(braval) : Add ISR implementation here.
  return status;
}

zx_status_t AmlMipiDevice::MipiAdapInit(const fuchsia_hardware_mipicsi::wire::MipiAdapInfo& info) {
  // TODO(braval):    Add support for DOL_MODE
  zx_status_t status = ValidateAdapInfo(info);
  if (status != ZX_OK) {
    return status;
  }

  // Stop any active DDR reader/frontend DMA and hold the frontend in reset before
  // touching ring_buffer_vmo_ or reprogramming adapter registers.
  auto frontend_reg = mipi_adap_mmio_->View(FRONTEND_BASE, kFrontEnd0Size);
  auto reader_reg = mipi_adap_mmio_->View(RD_BASE, kReaderSize);
  reader_reg.ClearBits32(1u << 0, MIPI_ADAPT_DDR_RD0_CNTL0);
  MipiAdapReset();
  frontend_reg.Write32(1, CSI2_CLK_RESET);
  (void)frontend_reg.ReadBack32(CSI2_CLK_RESET);

  if (info.mode == fuchsia_hardware_mipicsi::wire::MipiModes::kDdrMode) {
    status = InitBuffer(info, kDdrModeSize);
    if (status != ZX_OK) {
      return status;
    }
    // TODO(braval): Setup ring buffers phys. address.

    if (!irq_thread_.has_value()) {
      // Start thermal notification thread.
      auto start_thread = [](void* arg) -> int {
        return static_cast<AmlMipiDevice*>(arg)->AdapterIrqHandler();
      };

      running_.store(true);

      thrd_t irq_thread;
      int rc = thrd_create_with_name(&irq_thread, start_thread, this, "adapter_irq_thread");
      if (rc != thrd_success) {
        return ZX_ERR_INTERNAL;
      }
      irq_thread_ = irq_thread;
    }
  }

  // Release the Frontend from reset.
  frontend_reg.Write32(0, CSI2_CLK_RESET);

  // default setting : 720p & RAW12
  status = AdapFrontendInit(info);
  if (status != ZX_OK) {
    return status;
  }

  status = AdapReaderInit(info);
  if (status != ZX_OK) {
    return status;
  }

  status = AdapPixelInit(info);
  if (status != ZX_OK) {
    return status;
  }

  status = AdapAlignInit(info);
  if (status != ZX_OK) {
    return status;
  }

  return status;
}

void AmlMipiDevice::MipiAdapStart(const fuchsia_hardware_mipicsi::wire::MipiAdapInfo& info) {
  AdapAlignStart(info);
  AdapPixelStart(info);
  AdapReaderStart(info);
  AdapFrontEndStart(info);
}

void AmlMipiDevice::MipiAdapReset() {
  auto frontend_reg = mipi_adap_mmio_->View(FRONTEND_BASE, kFrontEnd0Size);
  auto align_reg = mipi_adap_mmio_->View(ALIGN_BASE, kAlignSize);

  frontend_reg.Write32(0x0, CSI2_CLK_RESET);
  frontend_reg.Write32(0x6, CSI2_CLK_RESET);
  frontend_reg.Write32(0x001f0000, CSI2_GEN_CTRL0);
  align_reg.Write32(0xf0000000, MIPI_OTHER_CNTL0);
  align_reg.Write32(0x00000000, MIPI_OTHER_CNTL0);
}

}  // namespace camera
