// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// DO NOT EDIT. Generated from FIDL library
//   zbi (//sdk/fidl/zbi/driver-config.fidl)
// by zither, a Fuchsia platform tool.

#ifndef LIB_ZBI_FORMAT_DRIVER_CONFIG_H_
#define LIB_ZBI_FORMAT_DRIVER_CONFIG_H_

#include <stdint.h>

#if defined(__cplusplus)
extern "C" {
#endif

// ZBI_TYPE_KERNEL_DRIVER item types (for zbi_header_t.extra)
typedef uint32_t zbi_kernel_driver_t;

// 'PSCI'
#define ZBI_KERNEL_DRIVER_ARM_PSCI ((zbi_kernel_driver_t)(0x49435350u))

// 'PSCS'
#define ZBI_KERNEL_DRIVER_ARM_PSCI_CPU_SUSPEND ((zbi_kernel_driver_t)(0x53435350u))

// 'GIC2'
#define ZBI_KERNEL_DRIVER_ARM_GIC_V2 ((zbi_kernel_driver_t)(0x32434947u))

// 'GIC3'
#define ZBI_KERNEL_DRIVER_ARM_GIC_V3 ((zbi_kernel_driver_t)(0x33434947u))

// 'ATIM'
#define ZBI_KERNEL_DRIVER_ARM_GENERIC_TIMER ((zbi_kernel_driver_t)(0x4d495441u))

// 'ATMM'
#define ZBI_KERNEL_DRIVER_ARM_GENERIC_TIMER_MMIO ((zbi_kernel_driver_t)(0x4d4d5441u))

// 'PL0U'
#define ZBI_KERNEL_DRIVER_PL011_UART ((zbi_kernel_driver_t)(0x55304c50u))

// 'AMLU'
#define ZBI_KERNEL_DRIVER_AMLOGIC_UART ((zbi_kernel_driver_t)(0x554c4d41u))

// 'AMLH'
#define ZBI_KERNEL_DRIVER_AMLOGIC_HDCP ((zbi_kernel_driver_t)(0x484c4d41u))

// 'DW8U'
#define ZBI_KERNEL_DRIVER_DW8250_UART ((zbi_kernel_driver_t)(0x44573855u))

// 'RMLH' (typoed, originally intended to by 'AMLR')
#define ZBI_KERNEL_DRIVER_AMLOGIC_RNG ((zbi_kernel_driver_t)(0x484c4d52u))

// 'WD32'
#define ZBI_KERNEL_DRIVER_GENERIC32_WATCHDOG ((zbi_kernel_driver_t)(0x32334457u))

// 'GENI'
#define ZBI_KERNEL_DRIVER_GENI_UART ((zbi_kernel_driver_t)(0x494E4547u))

// '8250'
#define ZBI_KERNEL_DRIVER_I8250_PIO_UART ((zbi_kernel_driver_t)(0x30353238u))

// '825M'
#define ZBI_KERNEL_DRIVER_I8250_MMIO32_UART ((zbi_kernel_driver_t)(0x4d353238u))

// '825B'
#define ZBI_KERNEL_DRIVER_I8250_MMIO8_UART ((zbi_kernel_driver_t)(0x42353238u))

// 'MMTP'
#define ZBI_KERNEL_DRIVER_MOTMOT_POWER ((zbi_kernel_driver_t)(0x4d4d5450u))

// '370P'
#define ZBI_KERNEL_DRIVER_AS370_POWER ((zbi_kernel_driver_t)(0x50303733u))

// 'MNFP'
#define ZBI_KERNEL_DRIVER_MOONFLOWER_POWER ((zbi_kernel_driver_t)(0x4d4e4650u))

// 'IRSP'
#define ZBI_KERNEL_DRIVER_IRIS_POWER ((zbi_kernel_driver_t)(0x49525350u))

// 'PLMP'
#define ZBI_KERNEL_DRIVER_PALOMINO_POWER ((zbi_kernel_driver_t)(0x504c4d50u))

// 'IMXU'
#define ZBI_KERNEL_DRIVER_IMX_UART ((zbi_kernel_driver_t)(0x55584d49u))

// 'PLIC'
#define ZBI_KERNEL_DRIVER_RISCV_PLIC ((zbi_kernel_driver_t)(0x43494C50u))

// 'RTIM'
#define ZBI_KERNEL_DRIVER_RISCV_GENERIC_TIMER ((zbi_kernel_driver_t)(0x4D495452u))

// 'PXAU'
#define ZBI_KERNEL_DRIVER_PXA_UART ((zbi_kernel_driver_t)(0x50584155u))

// 'EXYU'
#define ZBI_KERNEL_DRIVER_EXYNOS_USI_UART ((zbi_kernel_driver_t)(0x45585955u))

// `QRNG`
#define ZBI_KERNEL_DRIVER_QCOM_RNG ((zbi_kernel_driver_t)(0x474E5251u))

// 'QMMU' in ASCII (historical spelling; kept as-is for compatibility).
#define ZBI_KERNEL_DRIVER_ARM_SMMU_V2 ((zbi_kernel_driver_t)(0x554D4D51u))

// 'SMV3'
#define ZBI_KERNEL_DRIVER_ARM_SMMU_V3 ((zbi_kernel_driver_t)(0x33564D53u))

// 'CPEM'
#define ZBI_KERNEL_DRIVER_CPU_ENERGY_MODEL ((zbi_kernel_driver_t)(0x4d455043u))

// 'SSTT'
#define ZBI_KERNEL_DRIVER_SST_TIMER ((zbi_kernel_driver_t)(0x54545353u))

// Kernel driver struct that can be used for simple drivers.
// Used by ZBI_KERNEL_DRIVER_PL011_UART, ZBI_KERNEL_DRIVER_AMLOGIC_UART, and
// ZBI_KERNEL_DRIVER_GENI_UART, ZBI_KERNEL_DRIVER_I8250_MMIO_UART.
typedef struct {
  uint64_t mmio_phys;
  uint32_t irq;
  uint32_t flags;
} zbi_dcfg_simple_t;

typedef uint32_t zbi_kernel_driver_irq_flags_t;

// When no flag is set, implies no information was obtained, and the
// kernel will apply default configuration as it sees fit.
#define ZBI_KERNEL_DRIVER_IRQ_FLAGS_EDGE_TRIGGERED \
  ((zbi_kernel_driver_irq_flags_t)((uint32_t)(1u) << 0))
#define ZBI_KERNEL_DRIVER_IRQ_FLAGS_LEVEL_TRIGGERED \
  ((zbi_kernel_driver_irq_flags_t)((uint32_t)(1u) << 1))

// Interpretation depends on whether is edge or level triggered.
// When `LEVEL_TRIGGERED` refers to `ACTIVE_LOW`.
// When `EDGE_TRIGGERED` refers to `HIGH_TO_LOW`.
#define ZBI_KERNEL_DRIVER_IRQ_FLAGS_POLARITY_LOW \
  ((zbi_kernel_driver_irq_flags_t)((uint32_t)(1u) << 2))

// Interpretation depends on whether is edge or level triggered.
// When `LEVEL_TRIGGERED` refers to `ACTIVE_HIGH`.
// When `EDGE_TRIGGERED` refers to `LOW_TO_HIGH`.
#define ZBI_KERNEL_DRIVER_IRQ_FLAGS_POLARITY_HIGH \
  ((zbi_kernel_driver_irq_flags_t)((uint32_t)(1u) << 3))

// Used by ZBI_KERNEL_DRIVER_I8250_PIO_UART.
typedef struct {
  uint16_t base;
  uint16_t reserved;
  uint32_t irq;
} zbi_dcfg_simple_pio_t;

// for ZBI_KERNEL_DRIVER_ARM_PSCI
typedef struct {
  uint8_t use_hvc;
  uint8_t reserved[7];
  uint64_t shutdown_args[3];
  uint64_t reboot_args[3];
  uint64_t reboot_bootloader_args[3];
  uint64_t reboot_recovery_args[3];
} zbi_dcfg_arm_psci_driver_t;

// for ZBI_KERNEL_DRIVER_ARM_GIC_V2
typedef struct {
  uint64_t mmio_phys;
  uint64_t msi_frame_phys;
  uint64_t gicd_offset;
  uint64_t gicc_offset;
  uint64_t gich_offset;
  uint64_t gicv_offset;
  uint32_t ipi_base;
  uint8_t optional;
  uint8_t use_msi;
  uint16_t reserved;
} zbi_dcfg_arm_gic_v2_driver_t;

// for ZBI_KERNEL_DRIVER_ARM_GIC_V3
typedef struct {
  uint64_t mmio_phys;
  uint64_t gicd_offset;
  uint64_t gicr_offset;
  uint64_t gicr_stride;
  uint64_t its_phys;
  uint32_t ipi_base;
  uint8_t optional;
  uint8_t reserved1[3];
} zbi_dcfg_arm_gic_v3_driver_t;

// for ZBI_KERNEL_DRIVER_ARM_GENERIC_TIMER
typedef struct {
  uint32_t irq_phys;
  uint32_t irq_virt;
  uint32_t irq_sphys;
  uint32_t freq_override;
} zbi_dcfg_arm_generic_timer_driver_t;

typedef struct {
  // Base address for the frame's EL1 view.
  uint64_t mmio_phys_el1;

  // Base address for the frame's EL0 view.
  // This is optional.
  uint64_t mmio_phys_el0;

  // IRQ information for physical timer. This is mandatory.
  uint32_t irq_phys;

  // Same scheme as `DcfgSimple::irq`. This is mandatory.
  uint32_t irq_phys_flags;

  // IRQ information for virtual timer.
  // This is optional.
  // When is not present both `irq_virt` and `irq_virt_flags` will be zero.
  uint32_t irq_virt;

  // Same scheme as `DcfgSimple::irq`.
  uint32_t irq_virt_flags;
} zbi_dcfg_arm_generic_timer_mmio_frame_t;

// for ZBI_KERNEL_DRIVER_ARM_GENERIC_TIMER_MMIO
typedef struct {
  // Base address of `CNTCTLBase` frame.
  uint64_t mmio_phys;

  // The frequency of the main counter for the timer.
  uint32_t frequency;

  // Bitmask containing the set of active frames.
  // The `i-th` frame is considered active iff the `i`-th bit is set.
  // Note: While there may be up to 8 frames, both missing and disabled frames are treated
  // as inactive. Disabled frame information will be present, while missing frames will be zeroed.
  uint8_t active_frames_mask;
  uint8_t reserved0[3];

  // Information for each individual frame.
  // Inactive frames must be zero-filled.
  zbi_dcfg_arm_generic_timer_mmio_frame_t frames[8];
} zbi_dcfg_arm_generic_timer_mmio_driver_t;

// for ZBI_KERNEL_DRIVER_SST_TIMER
//
// Always-on Subsystem Timer (SST), an external wakeup timer block that keeps
// counting across deep cluster idle states when per-CPU architectural timers
// stop.
typedef struct {
  // Base physical address of the SST register block (4 KiB global CSR frame at +0x0000,
  // followed by 4 KiB timer channel frames at +0x1000 * (channel + 1)).
  uint64_t mmio_phys;

  // GIC Shared Peripheral Interrupt (SPI) INTID for `channel` (32..=1019).
  uint32_t irq;

  // `ZBI_KERNEL_DRIVER_IRQ_FLAGS_*` trigger mode and polarity bits for `irq`. Must be
  // `LEVEL_TRIGGERED | POLARITY_HIGH`; the channel output is level-high while a comparator
  // trip is latched.
  zbi_kernel_driver_irq_flags_t irq_flags;

  // Counter clock frequency in Hz.
  uint32_t frequency_hz;

  // Hardware timer channel index (`>= 1`; channel 0 is read-only).
  uint32_t channel;
} zbi_dcfg_sst_timer_driver_t;

// for ZBI_KERNEL_DRIVER_AMLOGIC_HDCP
typedef struct {
  uint64_t preset_phys;
  uint64_t hiu_phys;
  uint64_t hdmitx_phys;
} zbi_dcfg_amlogic_hdcp_driver_t;

// for ZBI_KERNEL_DRIVER_AMLOGIC_RNG
typedef struct {
  uint64_t rng_data_phys;
  uint64_t rng_status_phys;
  uint64_t rng_refresh_interval_usec;
} zbi_dcfg_amlogic_rng_driver_t;

// Defines a register write action for a generic kernel watchdog driver.  An
// action consists of the following steps.
//
// 1) Read from the register located a physical address |addr|
// 2) Clear all of the bits in the value which was read using the |clr_mask|
// 3) Set all of the bits in the value using the |set_mask|
// 4) Write this value back to the address located at addr
typedef struct {
  uint64_t addr;
  uint32_t clr_mask;
  uint32_t set_mask;
} zbi_dcfg_generic32_watchdog_action_t;

typedef uint32_t zbi_kernel_driver_generic32_watchdog_flags_t;

#define ZBI_KERNEL_DRIVER_GENERIC32_WATCHDOG_FLAGS_ENABLED \
  ((zbi_kernel_driver_generic32_watchdog_flags_t)((uint32_t)(1u) << 0))

// 1ms
#define ZBI_KERNEL_DRIVER_GENERIC32_WATCHDOG_MIN_PERIOD ((int64_t)(1000000u))

// Definitions of actions which may be taken by a generic 32 bit watchdog timer
// kernel driver which may be passed by a bootloader.  Field definitions are as
// follows.
typedef struct {
  // The address and masks needed to "pet" (aka, dismiss) a hardware watchdog timer.
  zbi_dcfg_generic32_watchdog_action_t pet_action;

  // The address and masks needed to enable a hardware watchdog timer.  If enable
  // is an unsupported operation, the addr of the |enable_action| shall be zero.
  zbi_dcfg_generic32_watchdog_action_t enable_action;

  // The address and masks needed to disable a hardware watchdog timer.  If
  // disable is an unsupported operation, the addr of the |disable_action| shall
  // be zero.
  zbi_dcfg_generic32_watchdog_action_t disable_action;

  // The period of the watchdog timer given in nanoseconds.  When enabled, the
  // watchdog timer driver must pet the watch dog at least this often.  The value
  // must be at least 1 mSec, typically much larger (on the order of a second or
  // two).
  int64_t watchdog_period_nsec;

  // Storage for additional flags.  Currently, only one flag is defined,
  // "FLAG_ENABLED".  When this flag is set, it indicates that the watchdog timer
  // was left enabled by the bootloader at startup.
  zbi_kernel_driver_generic32_watchdog_flags_t flags;
  uint32_t reserved;
} zbi_dcfg_generic32_watchdog_t;

// for ZBI_KERNEL_DRIVER_RISCV_PLIC
typedef struct {
  // Physical address of the PLIC MMIO region.
  uint64_t mmio_phys;

  // Size in bytes of the PLIC MMIO region.
  uint32_t size_bytes;

  // Number of supported IRQs.
  uint32_t num_irqs;
} zbi_dcfg_riscv_plic_driver_t;

// for ZBI_KERNEL_DRIVER_RISCV_GENERIC_TIMER
typedef struct {
  uint32_t freq_hz;
  uint32_t reserved;
} zbi_dcfg_riscv_generic_timer_driver_t;

typedef uint32_t zbi_arm_psci_cpu_suspend_state_flags_t;

// If set, when entering the associated low power state the CPU's architectural timer will be
// turned off, making it an unsuitable source for exiting the low power state.
// A different source must be programmed.
#define ZBI_ARM_PSCI_CPU_SUSPEND_STATE_FLAGS_LOCAL_TIMER_STOPS \
  ((zbi_arm_psci_cpu_suspend_state_flags_t)((uint32_t)(1u) << 0))

// If set, the PSCI CPU Suspend operation will affect the entire power domain, implying all other
// CPUs of the power domain must be in a low power mode. That is, the last CPU in the power
// domain is the one to enter this power state.
#define ZBI_ARM_PSCI_CPU_SUSPEND_STATE_FLAGS_TARGETS_POWER_DOMAIN \
  ((zbi_arm_psci_cpu_suspend_state_flags_t)((uint32_t)(1u) << 1))

// The ZBI_KERNEL_DRIVER_ARM_PSCI_CPU_SUSPEND's payload consists on any number of
// `DcfgArmPsciCpuSuspendState` entries.
//
// The length of the item is `sizeof(zbi_dcfg_arm_psci_cou_suspend_state_t)` times the number of
// entries. Each entry describes an 'idle state' that can be entered through PSCI CPU Suspend call.
//
// Entries in the table may be in any order, and only a single item of type
// ZBI_KERNEL_DRIVER_ARM_PSCI_CPU_SUSPEND should be present in the ZBI.
typedef struct {
  // Unique identifier representing this suspend state.
  uint32_t id;

  // PSCI power_state as described in "Section 5.4.2. of Arm Power State Coordination Interface"
  // v1.3.
  uint32_t power_state;
  zbi_arm_psci_cpu_suspend_state_flags_t flags;

  // Latency in microseconds to enter the low power state.
  uint32_t entry_latency_us;

  // Latency in microseconds to exit the low power state.
  uint32_t exit_latency_us;

  // Minimum time in microseconds, including `entry_latency`, to stay in this low power state.
  // Spending less time would be inefficient energy-wise.
  uint32_t min_residency_us;

  // Bit `i` is set iff the CPU with logical ID `i`, as given by the `logical_ids` of the
  // ZBI_TYPE_CPU_TOPOLOGY processor nodes, may enter this state. CPUs with logical IDs of 64 or
  // greater cannot be described.
  //
  // If `flags` includes TARGETS_POWER_DOMAIN, these are the CPUs of the power domain that the
  // state powers down, and all of them must be idle before it can be entered. A devicetree
  // domain idle state shared by several power domains is described by one entry per domain.
  // Otherwise, each of these CPUs may enter the state on its own.
  uint64_t cpu_mask;
} zbi_dcfg_arm_psci_cpu_suspend_state_t;

typedef uint32_t zbi_qcom_rng_flags_t;

// The driver has been handed off, configured and initialized.
#define ZBI_QCOM_RNG_FLAGS_ENABLED ((zbi_qcom_rng_flags_t)((uint32_t)(1u) << 0))

typedef struct {
  // Base address of the register banks for the device.
  uint64_t mmio_phys;
  zbi_qcom_rng_flags_t flags;
  uint8_t reserved[4];
} zbi_dcfg_qcom_rng_t;

#define ZBI_KERNEL_DRIVER_SMMU_MAX_IRQS ((uint32_t)(128u))

#define ZBI_KERNEL_DRIVER_SMMU_MAX_HANDOFF_SMRS ((uint32_t)(16u))

// The IRQ flags as they would be reported by a device tree description.
typedef uint32_t zbi_arm_smmu_irq_flags_t;

// A rising edge triggered interrupt.
#define ZBI_ARM_SMMU_IRQ_FLAGS_RISING_EDGE ((zbi_arm_smmu_irq_flags_t)((uint32_t)(1u) << 0))

// A falling edge triggered interrupt.
#define ZBI_ARM_SMMU_IRQ_FLAGS_FALLING_EDGE ((zbi_arm_smmu_irq_flags_t)((uint32_t)(1u) << 1))

// An active high level triggered interrupt.
#define ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_HIGH ((zbi_arm_smmu_irq_flags_t)((uint32_t)(1u) << 2))

// An active low level triggered interrupt.
#define ZBI_ARM_SMMU_IRQ_FLAGS_ACTIVE_LOW ((zbi_arm_smmu_irq_flags_t)((uint32_t)(1u) << 3))

typedef struct {
  // The IRQ number reported as an "absolute" GIC interrupt index.  SMMU
  // interrupts are expected to be SPIs, and the SPI range of a GIC's
  // interrupt indices starts at 32.  Because of this, it can be assumed that
  // any interrupt number which is < 32 indicates an invalid interrupt.
  uint32_t num;

  // The IRQ flags as they would be reported by a device tree description.
  zbi_arm_smmu_irq_flags_t flags;
} zbi_dcfg_arm_smmu_irq_t;

// Flags describing an Arm SMMUv2 instance.
//
// Undefined bits must be zero; kernels reject entries with unknown bits set.
typedef uint32_t zbi_arm_smmu_v2_flags_t;

// The instance has no power when the kernel is entered; its registers
// must not be accessed until the kernel is told that it has been powered,
// so what the kernel would read from its ID registers is given by
// `S1_TS`, `PAGESIZE`, `numpagendxb`, `numsidb`, and `oas` instead.
#define ZBI_ARM_SMMU_V2_FLAGS_OFF_AT_BOOT ((zbi_arm_smmu_v2_flags_t)((uint32_t)(1u) << 0))

// SMMU_IDR0.S1TS (stage 1 translation is supported).
// Only meaningful when `OFF_AT_BOOT` is set; must be zero otherwise.
#define ZBI_ARM_SMMU_V2_FLAGS_S1_TS ((zbi_arm_smmu_v2_flags_t)((uint32_t)(1u) << 1))

// SMMU_IDR1.PAGESIZE (register pages are 64KB when set, 4KB when clear).
// Only meaningful when `OFF_AT_BOOT` is set; must be zero otherwise.
#define ZBI_ARM_SMMU_V2_FLAGS_PAGESIZE ((zbi_arm_smmu_v2_flags_t)((uint32_t)(1u) << 2))

// Permanent "do not use" sentinel bit; a boot shim sets it when an
// off-at-boot instance's description is incomplete or invalid so the
// kernel refuses the instance without reading its unpowered registers.
// Must be zero in valid items.
#define ZBI_ARM_SMMU_V2_FLAGS_DO_NOT_USE ((zbi_arm_smmu_v2_flags_t)((uint32_t)(1u) << 3))

// The instance is an Arm CoreLink MMU-500 (or compatible variant using
// MMU-500 `SMMU_sACR` and `SMMU_CBn_ACTLR` definitions).  Applies whether
// `OFF_AT_BOOT` is set or not.
#define ZBI_ARM_SMMU_V2_FLAGS_MMU_500 ((zbi_arm_smmu_v2_flags_t)((uint32_t)(1u) << 4))

// Boot-to-driver parameters for an Arm SMMUv2 instance.
//
// For an `OFF_AT_BOOT` instance `num_smr_override` and
// `num_context_banks_override` in `DcfgArmSmmuV2Driver` are not optional:
// they give the number of stream match register groups and of context banks
// the kernel may use, and must not be more than the instance has.
//
// The kernel checks all of this against the hardware once it has power.
// An instance which is laid out differently, or has less than was promised of
// it, is a fatal error.
typedef struct {
  zbi_arm_smmu_v2_flags_t flags;

  // SMMU_IDR1.NUMPAGENDXB (valid range `0..=7`).
  // Only meaningful when `flags` has `OFF_AT_BOOT` set; must be zero
  // otherwise.
  uint8_t numpagendxb;

  // SMMU_IDR0.NUMSIDB (the number of stream ID bits; valid range `0..=15`).
  // Only meaningful when `flags` has `OFF_AT_BOOT` set; must be zero
  // otherwise.
  uint8_t numsidb;

  // SMMU_IDR2.OAS (the output address size; valid range `0..=7`).
  // Only meaningful when `flags` has `OFF_AT_BOOT` set; must be zero
  // otherwise.
  uint8_t oas;

  // Must be zero.
  uint8_t reserved;
} zbi_dcfg_arm_smmu_v2_params_t;

typedef struct {
  // Base physical address of the SMMU address space.  This is also the start of
  // Global Register Space 0 in the SMMU.  The effective size of these registers
  // will be determined at runtime from the ID registers present in this first
  // page, specifically the number of context banks in IDR1.NUMCB.
  //
  // See:
  //
  // ARM System Memory Management Unit Architecture Specification
  // SMMU architecture version 2.0
  // ARM IHI 0062D.c
  //
  // for more details.
  uint64_t mmio_phys;

  // The number of context banks that a driver should limit itself to using,
  // or 0 if all discovered context banks are available for use.
  uint32_t num_context_banks_override;

  // The number of stream match registers that a driver should limit itself
  // to using, or 0 if all discovered SMRs are available for use.
  uint32_t num_smr_override;

  // An array of context bank interrupt definitions discovered during device
  // enumeration.  |irq_cnt| reports the total number of valid members while
  // |irqs|, while |global_irq_cnt| reports the total number of global
  // interrupts in |irqs|, with the rest of the interrupts being context bank
  // interrupts.  So:
  //
  // + IRQs [0, global_irq_cnt) are global interrupts
  // + IRQs [global_irq_cnt, irq_cnt) are context bank interrupts
  //   corresponding to context banks [0, irq_cnt - global_irq_cnt)
  uint32_t irq_cnt;
  uint32_t global_irq_cnt;
  zbi_dcfg_arm_smmu_irq_t irqs[128];

  // An array of stream IDs (defined using SMR value/mask encoding) which are
  // being "handed off" from the bootloader to the HLOS.  Downstream drivers
  // should take care to preserve the existing configuration for these stream
  // ids.  |handoff_smr_cnt| reports the number of members of |handoff_smrs|
  // which are valid.
  //
  // Note:  Stream ID ranges in SMRs are encoded using two 16 bit fields, a
  // value field and a mask field.  These two fields are packed into a single
  // 32-bit integer, with the mask packed into the upper 16 bits, and the
  // value packed into the lower 16 bits.
  uint32_t handoff_smr_cnt;
  uint32_t handoff_smrs[16];

  // Boot-to-driver instance parameters (such as hardware variant identity
  // and off-at-boot power state).
  zbi_dcfg_arm_smmu_v2_params_t params;

  // Must be zero.
  uint8_t reserved[20];
} zbi_dcfg_arm_smmu_v2_driver_t;

#define ZBI_KERNEL_DRIVER_SMMU_V3_MAX_HANDOFF_STREAM_IDS ((uint32_t)(16u))

// Flags describing an Arm SMMUv3 instance.
//
// Undefined bits must be zero; kernels reject entries with unknown bits set.
// Extending `DcfgArmSmmuV3Driver` beyond its fixed size requires defining a
// new `KernelDriver` item type.
typedef uint32_t zbi_arm_smmu_v3_flags_t;

// The event queue and global error interrupts share one interrupt, which
// is described by `eventq_irq`; `gerror_irq` is unused.
#define ZBI_ARM_SMMU_V3_FLAGS_COMBINED_IRQ ((zbi_arm_smmu_v3_flags_t)((uint32_t)(1u) << 0))

// The instance has no power when the kernel is entered, and its
// registers must not be accessed until the kernel is told that it has
// been powered.
//
// When `OFF_AT_BOOT` is set without the `EXPECTED_*_VALID` flags, the
// kernel assumes conservative provisional defaults until power-on (and
// probes the hardware once powered).  An unpowered instance cannot have
// active bootloader DMA streams, so `handoff_stream_id_cnt` must be zero
// when `OFF_AT_BOOT` is set (kernels ignore non-zero handoff streams).
#define ZBI_ARM_SMMU_V3_FLAGS_OFF_AT_BOOT ((zbi_arm_smmu_v3_flags_t)((uint32_t)(1u) << 1))

// `expected_stream_id_bits` is valid.  When clear,
// `expected_stream_id_bits` must be zero; kernels reject entries with a
// non-zero inactive value.
#define ZBI_ARM_SMMU_V3_FLAGS_EXPECTED_STREAM_ID_BITS_VALID \
  ((zbi_arm_smmu_v3_flags_t)((uint32_t)(1u) << 2))

// `EXPECTED_ATTR_PERMS_OVR` is valid.  When clear,
// `EXPECTED_ATTR_PERMS_OVR` must be zero; kernels reject entries with a
// non-zero inactive bit.
#define ZBI_ARM_SMMU_V3_FLAGS_EXPECTED_ATTR_PERMS_OVR_VALID \
  ((zbi_arm_smmu_v3_flags_t)((uint32_t)(1u) << 3))

// The value of SMMU_IDR1.ATTR_PERMS_OVR: whether the instance can
// override the privilege attribute of incoming transactions.  Only
// meaningful with `EXPECTED_ATTR_PERMS_OVR_VALID` (must be zero
// otherwise).  See `DcfgArmSmmuV3Driver` for the shared "expected"
// capability semantics.
#define ZBI_ARM_SMMU_V3_FLAGS_EXPECTED_ATTR_PERMS_OVR \
  ((zbi_arm_smmu_v3_flags_t)((uint32_t)(1u) << 4))

// Both the event queue and global error interrupts are delivered via
// SMMUv3 MSIs (`SMMU_EVENTQ_IRQ_CFG0..2`, `SMMU_GERROR_IRQ_CFG0..2`)
// targeting the interrupt controller's 32-bit SPI set-pending doorbell
// (`GICD_SETSPI_NSR`), rather than wired interrupt lines.  When
// `COMBINED_IRQ` is also set, both MSI sources target the single SPI
// described by `eventq_irq` (`gerror_irq` is unused).  Each active IRQ
// descriptor must specify `RISING_EDGE` and an SPI vector number valid on
// the interrupt controller, and the SMMU must implement `SMMU_IDR0.MSI`.
#define ZBI_ARM_SMMU_V3_FLAGS_MSI_IRQ ((zbi_arm_smmu_v3_flags_t)((uint32_t)(1u) << 5))

// The payload of a `ZBI_KERNEL_DRIVER_ARM_SMMU_V3` item is an array of one or
// more `DcfgArmSmmuV3Driver` entries, each describing one Arm SMMUv3 instance.
//
// The payload length is `count * sizeof(zbi_dcfg_arm_smmu_v3_driver_t)`.
// At most one `ZBI_KERNEL_DRIVER_ARM_SMMU_V3` item may appear in the ZBI.
//
// The "expected" capability fields (`expected_stream_id_bits`,
// `EXPECTED_ATTR_PERMS_OVR`) describe capabilities which the kernel would
// otherwise read from the instance's ID registers.  They exist for an
// `OFF_AT_BOOT` instance, whose registers cannot be read when the kernel must
// first decide which stream IDs exist and which mappings it can enforce.  They
// are optional; when omitted on an `OFF_AT_BOOT` instance, the kernel uses
// conservative provisional defaults.  The kernel checks any provided expected
// capabilities against the hardware once it has power, and an instance which
// can do less than was expected of it is a fatal error.
typedef struct {
  // Base physical address of the SMMU's register frame: register page 0,
  // which is followed by register page 1.  Each page is 64KB.
  //
  // See:
  //
  // Arm System Memory Management Unit Architecture Specification
  // SMMU architecture version 3
  // ARM IHI 0070
  //
  // for more details.
  uint64_t mmio_phys;

  // The interrupt which signals that the event queue has become non-empty.
  zbi_dcfg_arm_smmu_irq_t eventq_irq;

  // The interrupt which signals a global error.  Unused when `flags` has
  // `COMBINED_IRQ` set.
  zbi_dcfg_arm_smmu_irq_t gerror_irq;
  zbi_arm_smmu_v3_flags_t flags;

  // An array of sets of stream IDs which are being "handed off" from the
  // bootloader to the HLOS: devices using them were performing untranslated
  // (bypass) physical DMA when the bootloader handed off, and must be able
  // to keep doing so.  The kernel adopts these stream IDs with bypass STEs
  // rather than preserving bootloader stage-1 or stage-2 translation tables.
  // |handoff_stream_id_cnt| reports the number of members of
  // |handoff_stream_ids| which are valid.
  //
  // Note:  Each set is encoded using two 32 bit fields, a value field and a
  // mask field, packed into a single 64-bit integer with the mask in the
  // upper 32 bits and the value in the lower 32 bits.  A stream ID is in
  // the set if it equals the value in every bit position where the mask is
  // zero.
  uint32_t handoff_stream_id_cnt;
  uint64_t handoff_stream_ids[16];

  // The value of SMMU_IDR1.SIDSIZE: the number of stream ID bits the
  // instance implements (valid range `0..=32` per ARM IHI 0070 §6.3.2;
  // values `33..=63` are architecturally reserved).  Only meaningful when
  // `flags` has `EXPECTED_STREAM_ID_BITS_VALID` set; must be zero
  // otherwise (kernels reject entries with a non-zero inactive value or an
  // out-of-range valid value).  See `DcfgArmSmmuV3Driver` for the shared
  // "expected" capability semantics.
  uint8_t expected_stream_id_bits;
  uint8_t reserved[7];
} zbi_dcfg_arm_smmu_v3_driver_t;

#define ZBI_KERNEL_DRIVER_CPU_ENERGY_MODEL_MAX_OPPS ((uint32_t)(32u))

// Operating Performance Point (OPP) definition for CPU Energy Model.
typedef struct {
  // CPU frequency in kilohertz (kHz).
  uint32_t frequency_khz;

  // Relative compute capacity scale (unit-less, normalized relative to max capacity across power
  // domains, e.g. 1024 or 1000 scale).
  uint32_t capacity;

  // Power consumption in microwatts (uW).
  uint32_t power_uw;

  // Operating voltage in millivolts (mV).
  uint32_t voltage_mv;

  // Static leakage power while clock-gated at this OPP, in microwatts (uW).
  // Zero when uncharacterized.
  uint32_t static_power_uw;
} zbi_cpu_energy_model_opp_t;

// Performance / Power Domain definition for CPU Energy Model.
//
// The ZBI_KERNEL_DRIVER_IRIS_POWER / ZBI_KERNEL_DRIVER_PALOMINO_POWER /
// ZBI_KERNEL_DRIVER_CPU_ENERGY_MODEL payload consists of one or more
// `CpuEnergyModelDomain` entries. The length of the item is
// `sizeof(zbi_cpu_energy_model_domain_t)` times the number of domains.
typedef struct {
  uint64_t cpu_mask;
  uint64_t max_rate;
  uint32_t domain_id;
  uint32_t opp_count;
  zbi_cpu_energy_model_opp_t opps[32];
} zbi_cpu_energy_model_domain_t;

#if defined(__cplusplus)
}
#endif

#endif  // LIB_ZBI_FORMAT_DRIVER_CONFIG_H_
