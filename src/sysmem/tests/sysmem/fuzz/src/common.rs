// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared in-process sysmem setup and `arbitrary::Unstructured` constraint builders for sysmem
//! Rust fuzzers.

use arbitrary::{Arbitrary, Unstructured};
use fidl::endpoints::create_endpoints;
use fidl_fuchsia_images2 as fimages2;
use fidl_fuchsia_math as fmath;
#[allow(deprecated)]
use fidl_fuchsia_sysmem as fsysmem;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fuchsia_async as fasync;
use sysmem_server::{CreateArgs, SysmemServer};
#[allow(deprecated)]
pub use sysmem_version::default_v1_buffer_collection_constraints;

/// Typical upper bound on repeated constraint entries per fuzz input so normal iterations finish
/// quickly while occasional max-size counts (and out-of-bounds v1 count fields) still exercise
/// server bounds checks.
const MAX_FUZZ_IMAGE_FORMATS: usize = 4;
const MAX_FUZZ_COLOR_SPACES: usize = 4;
const MAX_FUZZ_HEAPS: usize = 4;
const MAX_FUZZ_PFM_ENTRIES: usize = 4;
const MAX_FUZZ_REQUIRED_MAX_SIZES: usize = 4;

fn arbitrary_opt<'a, T>(
    u: &mut Unstructured<'a>,
    f: impl FnOnce(&mut Unstructured<'a>) -> arbitrary::Result<T>,
) -> arbitrary::Result<Option<T>> {
    if bool::arbitrary(u)? { Ok(Some(f(u)?)) } else { Ok(None) }
}

/// Mixes boundary `u32` values (`0`, `1`, small dimensions, powers of two, `2^k - 1`,
/// `u32::MAX - 1`, `u32::MAX`) alongside arbitrary integers to exercise overflow and alignment
/// checks without getting stuck in huge multi-hundred-MB allocations.
fn arbitrary_u32_fuzz(u: &mut Unstructured<'_>) -> arbitrary::Result<u32> {
    match u.int_in_range(0u8..=9)? {
        0 => Ok(0),
        1 => Ok(1),
        2 => Ok(u32::from(u.int_in_range(2u8..=128)?)),
        3 => {
            let shift = u.int_in_range(0u8..=19)?;
            let shift = if shift <= 10 { shift } else { shift + 12 };
            Ok(1u32 << shift)
        }
        4 => Ok((1u32 << u.int_in_range(1u8..=31)?).wrapping_sub(1)),
        5 => Ok(u32::MAX - 1),
        6 => Ok(u32::MAX),
        _ => u32::arbitrary(u),
    }
}

/// Mixes boundary `u64` values (`0`, `1`, 16-bit sizes, powers of two, `u32::MAX - 1`, `u32::MAX`,
/// `u32::MAX + 1`, `u64::MAX - 1`, `u64::MAX`) alongside arbitrary 64-bit integers.
fn arbitrary_u64_fuzz(u: &mut Unstructured<'_>) -> arbitrary::Result<u64> {
    match u.int_in_range(0u8..=11)? {
        0 => Ok(0),
        1 => Ok(1),
        2 => Ok(u64::from(u16::arbitrary(u)?)),
        3 => {
            let shift = u.int_in_range(0u8..=28)?;
            let shift = if shift <= 16 { shift } else { shift + 35 };
            Ok(1u64 << shift)
        }
        4 => Ok(u64::from(u32::MAX) - 1),
        5 => Ok(u64::from(u32::MAX)),
        6 => Ok(u64::from(u32::MAX) + 1),
        7 => Ok(u64::MAX - 1),
        8 => Ok(u64::MAX),
        _ => u64::arbitrary(u),
    }
}

fn arbitrary_min_size_u32(u: &mut Unstructured<'_>) -> arbitrary::Result<u32> {
    match u.int_in_range(0u8..=7)? {
        0 => Ok(0),
        1..=4 => Ok(u32::from(u16::arbitrary(u)?)),
        5 => {
            let shift = u.int_in_range(0u8..=21)?;
            let shift = if shift <= 20 { shift } else { shift + 10 };
            Ok(1u32 << shift)
        }
        6 => Ok(if bool::arbitrary(u)? { u32::MAX } else { u32::MAX - 1 }),
        _ => u32::arbitrary(u),
    }
}

fn arbitrary_min_size_u64(u: &mut Unstructured<'_>) -> arbitrary::Result<u64> {
    match u.int_in_range(0u8..=7)? {
        0 => Ok(0),
        1..=4 => Ok(u64::from(u16::arbitrary(u)?)),
        5 => {
            let shift = u.int_in_range(0u8..=24)?;
            let shift = if shift <= 20 { shift } else { shift + 39 };
            Ok(1u64 << shift)
        }
        6 => match u.int_in_range(0u8..=3)? {
            0 => Ok(u64::from(u32::MAX)),
            1 => Ok(u64::from(u32::MAX) + 1),
            2 => Ok(u64::MAX - 1),
            _ => Ok(u64::MAX),
        },
        _ => u64::arbitrary(u),
    }
}

fn arbitrary_buffer_count(u: &mut Unstructured<'_>, max_small: u8) -> arbitrary::Result<u32> {
    match u.int_in_range(0u8..=9)? {
        0..=7 => Ok(u32::from(u.int_in_range(0..=max_small)?)),
        8 => Ok(if bool::arbitrary(u)? { u32::MAX } else { u32::MAX - 1 }),
        _ => u32::arbitrary(u),
    }
}

fn arbitrary_size_u(u: &mut Unstructured<'_>) -> arbitrary::Result<fmath::SizeU> {
    Ok(fmath::SizeU { width: arbitrary_u32_fuzz(u)?, height: arbitrary_u32_fuzz(u)? })
}

fn arbitrary_pixel_format(u: &mut Unstructured<'_>) -> arbitrary::Result<fimages2::PixelFormat> {
    // Mix well-known formats with arbitrary primitives so both valid negotiation paths and
    // unknown-format rejection paths get exercised.
    let raw = match u.int_in_range(0u8..=13)? {
        0 => fimages2::PixelFormat::R8G8B8A8.into_primitive(),
        1 => fimages2::PixelFormat::B8G8R8A8.into_primitive(),
        2 => fimages2::PixelFormat::Nv12.into_primitive(),
        3 => fimages2::PixelFormat::I420.into_primitive(),
        4 => fimages2::PixelFormat::R8.into_primitive(),
        5 => fimages2::PixelFormat::B8G8R8.into_primitive(),
        6 => fimages2::PixelFormat::R5G6B5.into_primitive(),
        7 => fimages2::PixelFormat::P010.into_primitive(),
        8 => fimages2::PixelFormat::A2B10G10R10.into_primitive(),
        9 => fimages2::PixelFormat::R8G8B8X8.into_primitive(),
        10 => fimages2::PixelFormat::DoNotCare.into_primitive(),
        11 => fimages2::PixelFormat::Invalid.into_primitive(),
        _ => u32::arbitrary(u)?,
    };
    Ok(fimages2::PixelFormat::from_primitive_allow_unknown(raw))
}

fn arbitrary_pixel_format_modifier(
    u: &mut Unstructured<'_>,
) -> arbitrary::Result<fimages2::PixelFormatModifier> {
    let raw = match u.int_in_range(0u8..=8)? {
        0 => fimages2::PixelFormatModifier::Linear.into_primitive(),
        1 => fimages2::PixelFormatModifier::IntelI915XTiled.into_primitive(),
        2 => fimages2::PixelFormatModifier::IntelI915YTiled.into_primitive(),
        3 => fimages2::PixelFormatModifier::ArmAfbc16X16.into_primitive(),
        4 => fimages2::PixelFormatModifier::GoogleGoldfishOptimal.into_primitive(),
        5 => fimages2::PixelFormatModifier::DoNotCare.into_primitive(),
        6 => fimages2::PixelFormatModifier::Invalid.into_primitive(),
        _ => u64::arbitrary(u)?,
    };
    Ok(fimages2::PixelFormatModifier::from_primitive_allow_unknown(raw))
}

fn arbitrary_color_space(u: &mut Unstructured<'_>) -> arbitrary::Result<fimages2::ColorSpace> {
    let raw = match u.int_in_range(0u8..=9)? {
        0 => fimages2::ColorSpace::Srgb.into_primitive(),
        1 => fimages2::ColorSpace::Rec601Ntsc.into_primitive(),
        2 => fimages2::ColorSpace::Rec709.into_primitive(),
        3 => fimages2::ColorSpace::Rec2020.into_primitive(),
        4 => fimages2::ColorSpace::Rec2100.into_primitive(),
        5 => fimages2::ColorSpace::DoNotCare.into_primitive(),
        6 => fimages2::ColorSpace::Passthrough.into_primitive(),
        7 => fimages2::ColorSpace::Invalid.into_primitive(),
        _ => u32::arbitrary(u)?,
    };
    Ok(fimages2::ColorSpace::from_primitive_allow_unknown(raw))
}

fn arbitrary_pfm(u: &mut Unstructured<'_>) -> arbitrary::Result<fsysmem2::PixelFormatAndModifier> {
    Ok(fsysmem2::PixelFormatAndModifier {
        pixel_format: arbitrary_pixel_format(u)?,
        pixel_format_modifier: arbitrary_pixel_format_modifier(u)?,
    })
}

fn arbitrary_v2_usage(
    u: &mut Unstructured<'_>,
) -> arbitrary::Result<Option<fsysmem2::BufferUsage>> {
    match u.int_in_range(0u8..=7)? {
        // Active usage combinations without conflicting `none` bits so constraint negotiation is
        // heavily reached.
        0..=4 => {
            let cpu = arbitrary_opt(u, |u| match u.int_in_range(0u8..=3)? {
                0 => Ok(fsysmem2::CPU_USAGE_READ),
                1 => Ok(fsysmem2::CPU_USAGE_WRITE),
                2 => Ok(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
                _ => arbitrary_u32_fuzz(u),
            })?;
            let vulkan = arbitrary_opt(u, |u| {
                if bool::arbitrary(u)? {
                    Ok(fsysmem2::VULKAN_IMAGE_USAGE_SAMPLED
                        | fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT)
                } else {
                    arbitrary_u32_fuzz(u)
                }
            })?;
            let display = arbitrary_opt(u, |u| {
                if bool::arbitrary(u)? {
                    Ok(fsysmem2::DISPLAY_USAGE_LAYER)
                } else {
                    arbitrary_u32_fuzz(u)
                }
            })?;
            let video = arbitrary_opt(u, |u| {
                if bool::arbitrary(u)? {
                    Ok(fsysmem2::VIDEO_USAGE_HW_DECODER)
                } else {
                    arbitrary_u32_fuzz(u)
                }
            })?;
            let cpu = if cpu.is_none() && vulkan.is_none() && display.is_none() && video.is_none() {
                Some(fsysmem2::CPU_USAGE_READ | fsysmem2::CPU_USAGE_WRITE)
            } else {
                cpu
            };
            Ok(Some(fsysmem2::BufferUsage {
                none: None,
                cpu,
                vulkan,
                display,
                video,
                ..Default::default()
            }))
        }
        // Valid `NONE_USAGE` / `NONE_USAGE_PERMIT_ALLOCATION` paths.
        5 => {
            let none = if bool::arbitrary(u)? {
                fsysmem2::NONE_USAGE | fsysmem2::NONE_USAGE_PERMIT_ALLOCATION
            } else {
                fsysmem2::NONE_USAGE
            };
            Ok(Some(fsysmem2::BufferUsage { none: Some(none), ..Default::default() }))
        }
        // Unset `usage` table.
        6 => Ok(None),
        // Completely raw usage bits (exercises conflicting `none` + active usage, zero bits, etc.).
        _ => Ok(Some(fsysmem2::BufferUsage {
            none: arbitrary_opt(u, arbitrary_u32_fuzz)?,
            cpu: arbitrary_opt(u, arbitrary_u32_fuzz)?,
            vulkan: arbitrary_opt(u, arbitrary_u32_fuzz)?,
            display: arbitrary_opt(u, arbitrary_u32_fuzz)?,
            video: arbitrary_opt(u, arbitrary_u32_fuzz)?,
            ..Default::default()
        })),
    }
}

#[allow(deprecated)]
fn arbitrary_v1_heap_type(u: &mut Unstructured<'_>) -> arbitrary::Result<fsysmem::HeapType> {
    match u.int_in_range(0u8..=7)? {
        0 | 1 => Ok(fsysmem::HeapType::SystemRam),
        2 => Ok(fsysmem::HeapType::Framebuffer),
        3 => Ok(fsysmem::HeapType::AmlogicSecure),
        4 => Ok(fsysmem::HeapType::AmlogicSecureVdec),
        5 => Ok(fsysmem::HeapType::GoldfishDeviceLocal),
        6 => Ok(fsysmem::HeapType::GoldfishHostVisible),
        _ => Ok(fsysmem::HeapType::from_primitive(u64::arbitrary(u)?)
            .unwrap_or(fsysmem::HeapType::Framebuffer)),
    }
}

#[allow(deprecated)]
fn arbitrary_v1_pixel_format_type(
    u: &mut Unstructured<'_>,
) -> arbitrary::Result<fsysmem::PixelFormatType> {
    const ALL: &[fsysmem::PixelFormatType] = &[
        fsysmem::PixelFormatType::R8G8B8A8,
        fsysmem::PixelFormatType::Bgra32,
        fsysmem::PixelFormatType::Nv12,
        fsysmem::PixelFormatType::I420,
        fsysmem::PixelFormatType::R8,
        fsysmem::PixelFormatType::R8G8,
        fsysmem::PixelFormatType::L8,
        fsysmem::PixelFormatType::Bgr24,
        fsysmem::PixelFormatType::Rgb565,
        fsysmem::PixelFormatType::A2R10G10B10,
        fsysmem::PixelFormatType::A2B10G10R10,
        fsysmem::PixelFormatType::Yv12,
        fsysmem::PixelFormatType::Yuy2,
        fsysmem::PixelFormatType::DoNotCare,
        fsysmem::PixelFormatType::M420,
        fsysmem::PixelFormatType::Mjpeg,
        fsysmem::PixelFormatType::Rgb332,
        fsysmem::PixelFormatType::Rgb2220,
        fsysmem::PixelFormatType::Invalid,
    ];
    let idx = u.int_in_range(0u8..=(ALL.len() as u8))? as usize;
    if idx < ALL.len() {
        Ok(ALL[idx])
    } else {
        Ok(fsysmem::PixelFormatType::from_primitive(u32::arbitrary(u)?)
            .unwrap_or(fsysmem::PixelFormatType::Invalid))
    }
}

#[allow(deprecated)]
fn arbitrary_v1_format_modifier_value(u: &mut Unstructured<'_>) -> arbitrary::Result<u64> {
    match u.int_in_range(0u8..=8)? {
        0 => Ok(fsysmem::FORMAT_MODIFIER_LINEAR),
        1 => Ok(fsysmem::FORMAT_MODIFIER_INTEL_I915_X_TILED),
        2 => Ok(fsysmem::FORMAT_MODIFIER_INTEL_I915_Y_TILED),
        3 => Ok(fsysmem::FORMAT_MODIFIER_ARM_AFBC_16_X16),
        4 => Ok(fsysmem::FORMAT_MODIFIER_GOOGLE_GOLDFISH_OPTIMAL),
        5 => Ok(fimages2::PixelFormatModifier::DoNotCare.into_primitive()),
        6 => Ok(fsysmem::FORMAT_MODIFIER_INVALID),
        _ => u64::arbitrary(u),
    }
}

#[allow(deprecated)]
fn arbitrary_v1_color_space_type(
    u: &mut Unstructured<'_>,
) -> arbitrary::Result<fsysmem::ColorSpaceType> {
    const ALL: &[fsysmem::ColorSpaceType] = &[
        fsysmem::ColorSpaceType::Srgb,
        fsysmem::ColorSpaceType::Rec601Ntsc,
        fsysmem::ColorSpaceType::Rec601NtscFullRange,
        fsysmem::ColorSpaceType::Rec601Pal,
        fsysmem::ColorSpaceType::Rec601PalFullRange,
        fsysmem::ColorSpaceType::Rec709,
        fsysmem::ColorSpaceType::Rec2020,
        fsysmem::ColorSpaceType::Rec2100,
        fsysmem::ColorSpaceType::PassThrough,
        fsysmem::ColorSpaceType::DoNotCare,
        fsysmem::ColorSpaceType::Invalid,
    ];
    let idx = u.int_in_range(0u8..=(ALL.len() as u8))? as usize;
    if idx < ALL.len() {
        Ok(ALL[idx])
    } else {
        Ok(fsysmem::ColorSpaceType::from_primitive(u32::arbitrary(u)?)
            .unwrap_or(fsysmem::ColorSpaceType::Invalid))
    }
}

#[allow(deprecated)]
fn arbitrary_v1_opt_u32(u: &mut Unstructured<'_>) -> arbitrary::Result<u32> {
    if bool::arbitrary(u)? { arbitrary_u32_fuzz(u) } else { Ok(0) }
}

/// Builds a fuzzed `fuchsia.sysmem.BufferCollectionConstraints` directly from raw fuzzing bytes so
/// V1 fuzzing exercises `v2_copy_from_v1_*` and V1 server code paths directly without rejecting
/// inputs during V2-to-V1 down-conversion.
#[allow(deprecated)]
pub fn arbitrary_v1_constraints(
    u: &mut Unstructured<'_>,
) -> arbitrary::Result<fsysmem::BufferCollectionConstraints> {
    if u.is_empty() {
        return Err(arbitrary::Error::NotEnoughData);
    }

    let mut c = sysmem_version::default_v1_buffer_collection_constraints();

    c.usage = match u.int_in_range(0u8..=7)? {
        0..=4 => {
            let cpu = if bool::arbitrary(u)? {
                match u.int_in_range(0u8..=2)? {
                    0 => fsysmem::CPU_USAGE_READ | fsysmem::CPU_USAGE_WRITE,
                    1 => fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN,
                    _ => arbitrary_u32_fuzz(u)?,
                }
            } else {
                0
            };
            let vulkan = if bool::arbitrary(u)? {
                fsysmem::VULKAN_IMAGE_USAGE_SAMPLED | fsysmem::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT
            } else {
                0
            };
            let display = if bool::arbitrary(u)? { fsysmem::DISPLAY_USAGE_LAYER } else { 0 };
            let video = if bool::arbitrary(u)? { fsysmem::VIDEO_USAGE_HW_DECODER } else { 0 };
            let cpu = if cpu == 0 && vulkan == 0 && display == 0 && video == 0 {
                fsysmem::CPU_USAGE_READ | fsysmem::CPU_USAGE_WRITE
            } else {
                cpu
            };
            fsysmem::BufferUsage { none: 0, cpu, vulkan, display, video }
        }
        5 => fsysmem::BufferUsage {
            none: fsysmem::NONE_USAGE,
            cpu: 0,
            vulkan: 0,
            display: 0,
            video: 0,
        },
        6 => fsysmem::BufferUsage { none: 0, cpu: 0, vulkan: 0, display: 0, video: 0 },
        _ => fsysmem::BufferUsage {
            none: arbitrary_u32_fuzz(u)?,
            cpu: arbitrary_u32_fuzz(u)?,
            vulkan: arbitrary_u32_fuzz(u)?,
            display: arbitrary_u32_fuzz(u)?,
            video: arbitrary_u32_fuzz(u)?,
        },
    };

    c.min_buffer_count_for_camping = arbitrary_buffer_count(u, 8)?;
    c.min_buffer_count_for_dedicated_slack = arbitrary_buffer_count(u, 8)?;
    c.min_buffer_count_for_shared_slack = arbitrary_buffer_count(u, 8)?;
    c.min_buffer_count = arbitrary_buffer_count(u, 8)?;
    c.max_buffer_count = arbitrary_buffer_count(u, 16)?;

    c.has_buffer_memory_constraints = bool::arbitrary(u)?;
    if c.has_buffer_memory_constraints {
        let mut bmc = sysmem_version::default_v1_buffer_memory_constraints();
        bmc.min_size_bytes = arbitrary_min_size_u32(u)?;
        bmc.max_size_bytes = match u.int_in_range(0u8..=3)? {
            0 => 0,
            1 => u32::MAX,
            _ => arbitrary_u32_fuzz(u)?,
        };
        bmc.physically_contiguous_required = bool::arbitrary(u)?;
        bmc.secure_required = bool::arbitrary(u)?;
        bmc.ram_domain_supported = bool::arbitrary(u)?;
        bmc.cpu_domain_supported = bool::arbitrary(u)?;
        bmc.inaccessible_domain_supported = bool::arbitrary(u)?;
        // Mix normal 0..=4 heap counts with occasional out-of-bounds counts (33..=64) to exercise
        // V1->V2 conversion bounds checks.
        bmc.heap_permitted_count = if u.int_in_range(0u8..=7)? == 7 {
            u32::from(u.int_in_range(33u8..=64u8)?)
        } else {
            u32::from(u.int_in_range(0u8..=MAX_FUZZ_HEAPS as u8)?)
        };
        let populate_heaps = (bmc.heap_permitted_count as usize).min(MAX_FUZZ_HEAPS);
        for slot in &mut bmc.heap_permitted[..populate_heaps] {
            *slot = arbitrary_v1_heap_type(u)?;
        }
        c.buffer_memory_constraints = bmc;
    }

    // Mix normal 0..=4 image_format_constraints_count with occasional out-of-bounds 33..=64.
    c.image_format_constraints_count = if u.int_in_range(0u8..=7)? == 7 {
        u32::from(u.int_in_range(33u8..=64u8)?)
    } else {
        u32::from(u.int_in_range(0u8..=MAX_FUZZ_IMAGE_FORMATS as u8)?)
    };
    let populate_ifc = (c.image_format_constraints_count as usize).min(MAX_FUZZ_IMAGE_FORMATS);
    for slot in &mut c.image_format_constraints[..populate_ifc] {
        let mut ifc = sysmem_version::default_v1_image_format_constraints();
        let has_format_modifier = bool::arbitrary(u)?;
        ifc.pixel_format = fsysmem::PixelFormat {
            type_: arbitrary_v1_pixel_format_type(u)?,
            has_format_modifier,
            format_modifier: fsysmem::FormatModifier {
                value: if has_format_modifier { arbitrary_v1_format_modifier_value(u)? } else { 0 },
            },
        };
        ifc.color_spaces_count = if u.int_in_range(0u8..=7)? == 7 {
            u32::from(u.int_in_range(33u8..=64u8)?)
        } else {
            u32::from(u.int_in_range(0u8..=MAX_FUZZ_COLOR_SPACES as u8)?)
        };
        let populate_cs = (ifc.color_spaces_count as usize).min(MAX_FUZZ_COLOR_SPACES);
        for cs_slot in &mut ifc.color_space[..populate_cs] {
            *cs_slot = fsysmem::ColorSpace { type_: arbitrary_v1_color_space_type(u)? };
        }
        ifc.min_coded_width = arbitrary_v1_opt_u32(u)?;
        ifc.max_coded_width = arbitrary_v1_opt_u32(u)?;
        ifc.min_coded_height = arbitrary_v1_opt_u32(u)?;
        ifc.max_coded_height = arbitrary_v1_opt_u32(u)?;
        ifc.min_bytes_per_row = arbitrary_v1_opt_u32(u)?;
        ifc.max_bytes_per_row = arbitrary_v1_opt_u32(u)?;
        ifc.max_coded_width_times_coded_height = arbitrary_v1_opt_u32(u)?;
        ifc.layers = match u.int_in_range(0u8..=7)? {
            0..=2 => 0,
            3..=6 => 1,
            _ => arbitrary_u32_fuzz(u)?,
        };
        ifc.coded_width_divisor = arbitrary_v1_opt_u32(u)?;
        ifc.coded_height_divisor = arbitrary_v1_opt_u32(u)?;
        ifc.bytes_per_row_divisor = arbitrary_v1_opt_u32(u)?;
        ifc.start_offset_divisor = arbitrary_v1_opt_u32(u)?;
        ifc.display_width_divisor = arbitrary_v1_opt_u32(u)?;
        ifc.display_height_divisor = arbitrary_v1_opt_u32(u)?;
        // Mix unset (0, 0), paired required dimensions, and half-set dimensions.
        match u.int_in_range(0u8..=5)? {
            0..=3 => {}
            4 => {
                ifc.required_min_coded_width = arbitrary_u32_fuzz(u)?;
                ifc.required_min_coded_height = arbitrary_u32_fuzz(u)?;
            }
            _ => {
                ifc.required_min_coded_width = arbitrary_u32_fuzz(u)?;
                ifc.required_min_coded_height = arbitrary_v1_opt_u32(u)?;
            }
        }
        match u.int_in_range(0u8..=5)? {
            0..=3 => {}
            4 => {
                ifc.required_max_coded_width = arbitrary_u32_fuzz(u)?;
                ifc.required_max_coded_height = arbitrary_u32_fuzz(u)?;
            }
            _ => {
                ifc.required_max_coded_width = arbitrary_u32_fuzz(u)?;
                ifc.required_max_coded_height = arbitrary_v1_opt_u32(u)?;
            }
        }
        ifc.required_min_bytes_per_row = arbitrary_v1_opt_u32(u)?;
        ifc.required_max_bytes_per_row = arbitrary_v1_opt_u32(u)?;
        *slot = ifc;
    }

    Ok(c)
}

/// Builds a fuzzed `Vec<T>` of typical length `0..=small_cap`, with a 1-in-16 chance of selecting
/// a near-max length (`max_count.saturating_sub(3)..=max_count`). Indices at or past `small_cap`
/// are padded with fixed defaults so boundary-length tests do not consume excessive fuzz input
/// bytes or blow up iteration time.
fn arbitrary_fuzz_vec<'a, T>(
    u: &mut Unstructured<'a>,
    small_cap: usize,
    max_count: usize,
    mut make_item: impl FnMut(&mut Unstructured<'a>) -> arbitrary::Result<T>,
    mut make_default: impl FnMut() -> T,
) -> arbitrary::Result<Vec<T>> {
    let count = if u.int_in_range(0u8..=15)? == 15 {
        u.int_in_range(max_count.saturating_sub(3)..=max_count)?
    } else {
        u.int_in_range(0..=small_cap)?
    };
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        if i >= small_cap {
            out.push(make_default());
        } else {
            out.push(make_item(u)?);
        }
    }
    Ok(out)
}

fn arbitrary_v2_buffer_memory_constraints(
    u: &mut Unstructured<'_>,
) -> arbitrary::Result<fsysmem2::BufferMemoryConstraints> {
    let heaps = arbitrary_fuzz_vec(
        u,
        MAX_FUZZ_HEAPS,
        fsysmem2::MAX_COUNT_BUFFER_MEMORY_CONSTRAINTS_PERMITTED_HEAPS as usize,
        |u| {
            let heap_type = match u.int_in_range(0u8..=2)? {
                0 => bind_fuchsia_sysmem_heap::HEAP_TYPE_SYSTEM_RAM.to_string(),
                1 => bind_fuchsia_sysmem_heap::HEAP_TYPE_FRAMEBUFFER.to_string(),
                _ => format!("fuzz.heap.{}", u8::arbitrary(u)?),
            };
            let id = match u.int_in_range(0u8..=3)? {
                0..=2 => 0,
                _ => arbitrary_u64_fuzz(u)?,
            };
            Ok(fsysmem2::Heap { heap_type: Some(heap_type), id: Some(id), ..Default::default() })
        },
        || fsysmem2::Heap {
            heap_type: Some(bind_fuchsia_sysmem_heap::HEAP_TYPE_SYSTEM_RAM.to_string()),
            id: Some(0),
            ..Default::default()
        },
    )?;
    let permitted_heaps = if heaps.is_empty() && bool::arbitrary(u)? { None } else { Some(heaps) };
    Ok(fsysmem2::BufferMemoryConstraints {
        min_size_bytes: arbitrary_opt(u, arbitrary_min_size_u64)?,
        max_size_bytes: arbitrary_opt(u, arbitrary_u64_fuzz)?,
        physically_contiguous_required: arbitrary_opt(u, bool::arbitrary)?,
        secure_required: arbitrary_opt(u, bool::arbitrary)?,
        ram_domain_supported: arbitrary_opt(u, bool::arbitrary)?,
        cpu_domain_supported: arbitrary_opt(u, bool::arbitrary)?,
        inaccessible_domain_supported: arbitrary_opt(u, bool::arbitrary)?,
        permitted_heaps,
        min_physical_base_alignment: arbitrary_opt(u, arbitrary_u64_fuzz)?,
        ..Default::default()
    })
}

fn arbitrary_v2_image_format_constraints(
    u: &mut Unstructured<'_>,
) -> arbitrary::Result<fsysmem2::ImageFormatConstraints> {
    let cs_vec = arbitrary_fuzz_vec(
        u,
        MAX_FUZZ_COLOR_SPACES,
        fsysmem2::MAX_COUNT_IMAGE_FORMAT_CONSTRAINTS_COLOR_SPACES as usize,
        arbitrary_color_space,
        || fimages2::ColorSpace::Srgb,
    )?;
    let color_spaces = if cs_vec.is_empty() && bool::arbitrary(u)? { None } else { Some(cs_vec) };

    let pixel_format_and_modifiers = arbitrary_opt(u, |u| {
        // Capped at `MAX_COUNT_PIXEL_FORMAT_AND_MODIFIERS` (64) so client FIDL encoding succeeds;
        // when paired with `pixel_format: Some(...)`, this still exercises the server's 65-entry
        // path in `flatten_pixel_format_and_modifiers`.
        arbitrary_fuzz_vec(
            u,
            MAX_FUZZ_PFM_ENTRIES,
            fsysmem2::MAX_COUNT_PIXEL_FORMAT_AND_MODIFIERS as usize,
            arbitrary_pfm,
            || fsysmem2::PixelFormatAndModifier {
                pixel_format: fimages2::PixelFormat::R8G8B8A8,
                pixel_format_modifier: fimages2::PixelFormatModifier::Linear,
            },
        )
    })?;

    let required_max_size_list = arbitrary_opt(u, |u| {
        arbitrary_fuzz_vec(
            u,
            MAX_FUZZ_REQUIRED_MAX_SIZES,
            fsysmem2::MAX_COUNT_IMAGE_FORMAT_CONSTRAINTS_REQUIRED_MAX_SIZE_LIST as usize,
            arbitrary_size_u,
            || fmath::SizeU { width: 64, height: 64 },
        )
    })?;

    #[allow(deprecated)]
    Ok(fsysmem2::ImageFormatConstraints {
        pixel_format: arbitrary_opt(u, arbitrary_pixel_format)?,
        pixel_format_modifier: arbitrary_opt(u, arbitrary_pixel_format_modifier)?,
        pixel_format_and_modifiers,
        color_spaces,
        min_size: arbitrary_opt(u, arbitrary_size_u)?,
        max_size: arbitrary_opt(u, arbitrary_size_u)?,
        min_bytes_per_row: arbitrary_opt(u, arbitrary_u32_fuzz)?,
        max_bytes_per_row: arbitrary_opt(u, arbitrary_u32_fuzz)?,
        max_width_times_height: arbitrary_opt(u, arbitrary_u64_fuzz)?,
        size_alignment: arbitrary_opt(u, arbitrary_size_u)?,
        bytes_per_row_divisor: arbitrary_opt(u, arbitrary_u32_fuzz)?,
        start_offset_divisor: arbitrary_opt(u, arbitrary_u32_fuzz)?,
        display_rect_alignment: arbitrary_opt(u, arbitrary_size_u)?,
        required_min_size: arbitrary_opt(u, arbitrary_size_u)?,
        required_max_size: arbitrary_opt(u, arbitrary_size_u)?,
        required_max_size_list,
        pad_for_block_size: arbitrary_opt(u, arbitrary_size_u)?,
        pad_beyond_image_size_bytes: arbitrary_opt(u, arbitrary_u64_fuzz)?,
        require_bytes_per_row_at_pixel_boundary: arbitrary_opt(u, bool::arbitrary)?,
        is_alpha_present: arbitrary_opt(u, bool::arbitrary)?,
        ..Default::default()
    })
}

/// Builds a fuzzed `fuchsia.sysmem2.BufferCollectionConstraints` from raw fuzzing bytes.
pub fn arbitrary_v2_constraints(
    u: &mut Unstructured<'_>,
) -> arbitrary::Result<fsysmem2::BufferCollectionConstraints> {
    if u.is_empty() {
        return Err(arbitrary::Error::NotEnoughData);
    }

    let usage = arbitrary_v2_usage(u)?;
    let buffer_memory_constraints = arbitrary_opt(u, arbitrary_v2_buffer_memory_constraints)?;

    let ifc_list = arbitrary_fuzz_vec(
        u,
        MAX_FUZZ_IMAGE_FORMATS,
        fsysmem2::MAX_COUNT_BUFFER_COLLECTION_CONSTRAINTS_IMAGE_FORMAT_CONSTRAINTS as usize,
        arbitrary_v2_image_format_constraints,
        || fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
            ..Default::default()
        },
    )?;
    let image_format_constraints =
        if ifc_list.is_empty() && bool::arbitrary(u)? { None } else { Some(ifc_list) };

    Ok(fsysmem2::BufferCollectionConstraints {
        usage,
        min_buffer_count_for_camping: arbitrary_opt(u, |u| arbitrary_buffer_count(u, 8))?,
        min_buffer_count_for_dedicated_slack: arbitrary_opt(u, |u| arbitrary_buffer_count(u, 8))?,
        min_buffer_count_for_shared_slack: arbitrary_opt(u, |u| arbitrary_buffer_count(u, 8))?,
        min_buffer_count: arbitrary_opt(u, |u| arbitrary_buffer_count(u, 8))?,
        max_buffer_count: arbitrary_opt(u, |u| arbitrary_buffer_count(u, 16))?,
        buffer_memory_constraints,
        image_format_constraints,
        ..Default::default()
    })
}

/// Runs `f` with a fresh in-process [`SysmemServer`] instance on a [`fasync::LocalExecutor`] and
/// guarantees `SysmemServer::shutdown` runs before the executor exits so handles never leak across
/// fuzz iterations.
const MAX_FUZZ_ALLOCATION_SIZE_BYTES: u64 = 4 * 1024 * 1024;

pub fn with_inproc_sysmem(f: impl AsyncFnOnce(&SysmemServer)) {
    let mut executor = fasync::LocalExecutor::default();
    executor.run_singlethreaded(async move {
        let server = SysmemServer::create(CreateArgs {
            disable_inspect_and_config: true,
            fail_secure_required_immediately: true,
            max_allocation_size: Some(MAX_FUZZ_ALLOCATION_SIZE_BYTES),
            ..Default::default()
        })
        .expect("SysmemServer::create");
        f(&server).await;
        drop(server);
    });
}

pub fn connect_v2_allocator(server: &SysmemServer) -> fsysmem2::AllocatorProxy {
    let (client, server_end) = create_endpoints::<fsysmem2::AllocatorMarker>();
    server.connect_allocator_v2(server_end);
    client.into_proxy()
}

#[allow(deprecated)]
pub fn connect_v1_allocator(server: &SysmemServer) -> fsysmem::AllocatorProxy {
    let (client, server_end) = create_endpoints::<fsysmem::AllocatorMarker>();
    server.connect_allocator_v1(server_end);
    client.into_proxy()
}
