// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Platform-specific pixel format cost comparison for tie-breaking among mutually supported
//! formats.

use fidl_fuchsia_images2 as fimages2;
use fidl_fuchsia_sysmem2 as fsysmem2;
use std::cmp::Ordering;

const DEFAULT_COST: f64 = f64::MAX;

/// Returns `true` if `a` contains all required bits `r`.
fn has_all_required_bits(a: u32, r: u32) -> bool {
    (r & a) == r
}

/// Returns `true` if `a` contains all required usage bits in `r`.
fn has_all_required_usage_bits(a: &fsysmem2::BufferUsage, r: &fsysmem2::BufferUsage) -> bool {
    has_all_required_bits(a.cpu.unwrap_or(0), r.cpu.unwrap_or(0))
        && has_all_required_bits(a.vulkan.unwrap_or(0), r.vulkan.unwrap_or(0))
        && has_all_required_bits(a.display.unwrap_or(0), r.display.unwrap_or(0))
        && has_all_required_bits(a.video.unwrap_or(0), r.video.unwrap_or(0))
}

fn shared_bits_count(a: u32, b: u32) -> u32 {
    (a & b).count_ones()
}

fn shared_usage_bits_count(a: &fsysmem2::BufferUsage, b: &fsysmem2::BufferUsage) -> u32 {
    shared_bits_count(a.cpu.unwrap_or(0), b.cpu.unwrap_or(0))
        + shared_bits_count(a.vulkan.unwrap_or(0), b.vulkan.unwrap_or(0))
        + shared_bits_count(a.display.unwrap_or(0), b.display.unwrap_or(0))
        + shared_bits_count(a.video.unwrap_or(0), b.video.unwrap_or(0))
}

/// Matches `entry` against the pre-extracted `query_pfm` and `usage` for a single
/// `image_format_constraints` element, returning `Some((shared_bits, cost))` when `entry` is valid
/// and satisfies all required usage bits.
fn match_entry(
    query_pfm: &fsysmem2::PixelFormatAndModifier,
    usage: &fsysmem2::BufferUsage,
    entry: &fsysmem2::FormatCostEntry,
) -> Option<(u32, f64)> {
    let cost = entry.cost.filter(|c| !c.is_nan())?;
    let key = entry.key.as_ref()?;
    let pixel_format = key.pixel_format?;
    let entry_pfm = fsysmem2::PixelFormatAndModifier {
        pixel_format,
        pixel_format_modifier: key
            .pixel_format_modifier
            .unwrap_or(fimages2::PixelFormatModifier::Linear),
    };
    if entry_pfm != *query_pfm {
        return None;
    }

    let default_usage = fsysmem2::BufferUsage::default();
    let entry_usage = key.buffer_usage_bits.as_ref().unwrap_or(&default_usage);
    if !has_all_required_usage_bits(usage, entry_usage) {
        return None;
    }
    Some((shared_usage_bits_count(usage, entry_usage), f64::from(cost)))
}

/// Breaks ties in a platform-specific way among the list of `PixelFormat`s that a set of
/// participants are all able to support.
///
/// Even when the mutually supported list is only 2 entries long, we typically want to prefer a
/// particular choice depending on considerations like max throughput, power usage, efficiency, etc.
///
/// The cost entries are loaded from persistent FIDL `fuchsia.sysmem2.FormatCosts` board config
/// files. Any matching entry takes precedence over the default `PixelFormat` sort order.
#[derive(Debug, Default, Clone)]
pub struct UsagePixelFormatCost {
    entries: Vec<fsysmem2::FormatCostEntry>,
}

impl UsagePixelFormatCost {
    /// Creates a new `UsagePixelFormatCost` from the ordered list of `FormatCostEntry` overrides.
    pub fn new(entries: Vec<fsysmem2::FormatCostEntry>) -> Self {
        Self { entries }
    }

    /// Compares the cost of two pixel formats in `constraints.image_format_constraints`, returning
    /// [`Ordering::Less`] if the first format is lower cost, [`Ordering::Equal`] if they are equal
    /// cost or unknown (`NaN` costs also compare as `Equal`), and [`Ordering::Greater`] if the
    /// first format is higher cost.
    ///
    /// By passing in the `BufferCollectionConstraints`, the implementation can consider other
    /// aspects of constraints in addition to the usage.
    ///
    /// # Panics
    /// Panics if `constraints.image_format_constraints` is `None` or either index is out of bounds.
    #[cfg(test)]
    fn compare(
        &self,
        constraints: &fsysmem2::BufferCollectionConstraints,
        image_format_constraints_index_a: usize,
        image_format_constraints_index_b: usize,
    ) -> Ordering {
        let cost_a = self.get_cost(constraints, image_format_constraints_index_a);
        let cost_b = self.get_cost(constraints, image_format_constraints_index_b);
        Self::compare_costs(cost_a, cost_b)
    }

    /// Compares two pre-computed costs returned by [`Self::get_cost`], returning
    /// [`Ordering::Less`] if `cost_a` is lower cost, [`Ordering::Equal`] if they are equal or
    /// either is `NaN`, and [`Ordering::Greater`] if `cost_a` is higher cost.
    pub fn compare_costs(cost_a: f64, cost_b: f64) -> Ordering {
        if cost_a < cost_b {
            Ordering::Less
        } else if cost_a > cost_b {
            Ordering::Greater
        } else {
            Ordering::Equal
        }
    }

    /// Computes the resolved cost of
    /// `constraints.image_format_constraints[image_format_constraints_index]` (falling back to
    /// `f64::MAX`, never `NaN`, if no entry matches).
    ///
    /// When two matching entries share the same number of usage bits, the later entry in `entries`
    /// wins (`>=`), allowing board-specific cost tables appended after generic cost tables to
    /// override earlier entries.
    ///
    /// Callers selecting a minimum across many candidates can call this once per candidate and
    /// cache the best cost rather than re-scanning the cost table for the incumbent best on every
    /// comparison.
    ///
    /// # Panics
    /// Panics if `constraints.image_format_constraints` is `None` or
    /// `image_format_constraints_index` is out of bounds.
    pub fn get_cost(
        &self,
        constraints: &fsysmem2::BufferCollectionConstraints,
        image_format_constraints_index: usize,
    ) -> f64 {
        let image_format_constraints = constraints
            .image_format_constraints
            .as_ref()
            .expect("image_format_constraints must be present");
        debug_assert!(image_format_constraints_index < image_format_constraints.len());

        let Some(query_pfm) = sysmem_version::pixel_format_and_modifier_from_constraints(
            &image_format_constraints[image_format_constraints_index],
        ) else {
            return DEFAULT_COST;
        };
        let default_usage = fsysmem2::BufferUsage::default();
        let usage = constraints.usage.as_ref().unwrap_or(&default_usage);

        let mut best: Option<(u32, f64)> = None;
        for entry in &self.entries {
            if let Some((shared_bits, cost)) = match_entry(&query_pfm, usage, entry)
                && best.is_none_or(|(best_bits, _)| shared_bits >= best_bits)
            {
                best = Some((shared_bits, cost));
            }
        }
        best.map(|(_, cost)| cost).unwrap_or(DEFAULT_COST)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_cost_entries(filenames: &[&str]) -> Vec<fsysmem2::FormatCostEntry> {
        let mut result = Vec::new();
        for filename in filenames {
            let data = std::fs::read(filename)
                .unwrap_or_else(|e| panic!("failed to read {filename}: {e}"));
            let format_costs: fsysmem2::FormatCosts = fidl::unpersist(&data)
                .unwrap_or_else(|e| panic!("failed to unpersist {filename}: {e}"));
            result.extend(format_costs.format_costs.unwrap());
        }
        result
    }

    fn load_arm_cost_entries() -> Vec<fsysmem2::FormatCostEntry> {
        load_cost_entries(&[
            "/pkg/data/format_costs/intel.format_costs_persistent_fidl",
            "/pkg/data/format_costs/arm_mali.format_costs_persistent_fidl",
            "/pkg/data/format_costs/video_decoder_nv12.format_costs_persistent_fidl",
        ])
    }

    fn load_generic_cost_entries() -> Vec<fsysmem2::FormatCostEntry> {
        load_cost_entries(&[
            // For historical reasons the "intel" format costs are treated as "generic" for tests.
            "/pkg/data/format_costs/intel.format_costs_persistent_fidl",
        ])
    }

    fn load_powervr_cost_entries() -> Vec<fsysmem2::FormatCostEntry> {
        load_cost_entries(&["/pkg/data/format_costs/powervr.format_costs_persistent_fidl"])
    }

    #[fuchsia::test]
    fn afbc() {
        let arm_costs = UsagePixelFormatCost::new(load_arm_cost_entries());
        let generic_costs = UsagePixelFormatCost::new(load_generic_cost_entries());

        for is_x in [false, true] {
            let constraints = fsysmem2::BufferCollectionConstraints {
                image_format_constraints: Some(vec![
                    fsysmem2::ImageFormatConstraints {
                        pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                        is_alpha_present: if is_x { Some(false) } else { None },
                        ..Default::default()
                    },
                    fsysmem2::ImageFormatConstraints {
                        pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                        pixel_format_modifier: Some(fimages2::PixelFormatModifier::ArmAfbc32X8),
                        is_alpha_present: if is_x { Some(false) } else { None },
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            };

            assert_eq!(arm_costs.compare(&constraints, 0, 1), Ordering::Greater);
            assert_eq!(arm_costs.compare(&constraints, 1, 0), Ordering::Less);
            assert_eq!(generic_costs.compare(&constraints, 0, 1), Ordering::Equal);
            assert_eq!(generic_costs.compare(&constraints, 1, 0), Ordering::Equal);
        }
    }

    #[fuchsia::test]
    fn intel_tiling() {
        let generic_costs = UsagePixelFormatCost::new(load_generic_cost_entries());

        for is_x in [false, true] {
            let tiling_types = [
                fimages2::PixelFormatModifier::IntelI915XTiled,
                fimages2::PixelFormatModifier::IntelI915YfTiled,
                fimages2::PixelFormatModifier::IntelI915YTiled,
            ];
            for modifier in tiling_types {
                let mut constraints = fsysmem2::BufferCollectionConstraints {
                    image_format_constraints: Some(vec![
                        fsysmem2::ImageFormatConstraints {
                            pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                            pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                            is_alpha_present: if is_x { Some(false) } else { None },
                            ..Default::default()
                        },
                        fsysmem2::ImageFormatConstraints {
                            pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                            pixel_format_modifier: Some(modifier),
                            is_alpha_present: if is_x { Some(false) } else { None },
                            ..Default::default()
                        },
                    ]),
                    ..Default::default()
                };
                assert_eq!(generic_costs.compare(&constraints, 0, 1), Ordering::Greater);
                assert_eq!(generic_costs.compare(&constraints, 1, 0), Ordering::Less);

                // Explicit linear should be treated the same as no format modifier value.
                constraints.image_format_constraints.as_mut().unwrap()[0].pixel_format_modifier =
                    None;
                assert_eq!(generic_costs.compare(&constraints, 0, 1), Ordering::Greater);
                assert_eq!(generic_costs.compare(&constraints, 1, 0), Ordering::Less);
            }

            // Formats are in ascending preference order (descending cost order).
            let modifier_list = [
                fimages2::PixelFormatModifier::Linear,
                fimages2::PixelFormatModifier::IntelI915XTiled,
                fimages2::PixelFormatModifier::IntelI915YTiled,
                fimages2::PixelFormatModifier::IntelI915YfTiled,
                fimages2::PixelFormatModifier::IntelI915YTiledCcs,
                fimages2::PixelFormatModifier::IntelI915YfTiledCcs,
            ];
            let constraints = fsysmem2::BufferCollectionConstraints {
                image_format_constraints: Some(
                    modifier_list
                        .iter()
                        .map(|&modifier| fsysmem2::ImageFormatConstraints {
                            pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                            pixel_format_modifier: Some(modifier),
                            is_alpha_present: if is_x { Some(false) } else { None },
                            ..Default::default()
                        })
                        .collect(),
                ),
                ..Default::default()
            };

            for i in 1..modifier_list.len() {
                assert_eq!(
                    generic_costs.compare(&constraints, i - 1, i),
                    Ordering::Greater,
                    "i={i}"
                );
                assert_eq!(generic_costs.compare(&constraints, i, i - 1), Ordering::Less, "i={i}");
            }
        }
    }

    #[fuchsia::test]
    fn arm_transaction_elimination() {
        let arm_costs = UsagePixelFormatCost::new(load_arm_cost_entries());
        let generic_costs = UsagePixelFormatCost::new(load_generic_cost_entries());

        for is_x in [false, true] {
            let constraints = fsysmem2::BufferCollectionConstraints {
                image_format_constraints: Some(vec![
                    fsysmem2::ImageFormatConstraints {
                        pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                        pixel_format_modifier: Some(fimages2::PixelFormatModifier::ArmAfbc32X8),
                        is_alpha_present: if is_x { Some(false) } else { None },
                        ..Default::default()
                    },
                    fsysmem2::ImageFormatConstraints {
                        pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                        pixel_format_modifier: Some(fimages2::PixelFormatModifier::ArmAfbc32X8Te),
                        is_alpha_present: if is_x { Some(false) } else { None },
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            };

            assert_eq!(arm_costs.compare(&constraints, 0, 1), Ordering::Greater);
            assert_eq!(arm_costs.compare(&constraints, 1, 0), Ordering::Less);
            assert_eq!(generic_costs.compare(&constraints, 0, 1), Ordering::Equal);
            assert_eq!(generic_costs.compare(&constraints, 1, 0), Ordering::Equal);
        }
    }

    #[fuchsia::test]
    fn afbc_with_flags() {
        let arm_costs = UsagePixelFormatCost::new(load_arm_cost_entries());
        let generic_costs = UsagePixelFormatCost::new(load_generic_cost_entries());

        for is_x in [false, true] {
            // Formats are in ascending preference order (descending cost order).
            let modifier_list = [
                fimages2::PixelFormatModifier::Linear,
                fimages2::PixelFormatModifier::ArmAfbc16X16,
                fimages2::PixelFormatModifier::ArmAfbc16X16SplitBlockSparseYuv,
                fimages2::PixelFormatModifier::ArmAfbc16X16SplitBlockSparseYuvTiledHeader,
                fimages2::PixelFormatModifier::ArmAfbc16X16Te,
                fimages2::PixelFormatModifier::ArmAfbc16X16SplitBlockSparseYuvTe,
                fimages2::PixelFormatModifier::ArmAfbc16X16SplitBlockSparseYuvTeTiledHeader,
            ];
            let constraints = fsysmem2::BufferCollectionConstraints {
                image_format_constraints: Some(
                    modifier_list
                        .iter()
                        .map(|&modifier| fsysmem2::ImageFormatConstraints {
                            pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                            pixel_format_modifier: Some(modifier),
                            is_alpha_present: if is_x { Some(false) } else { None },
                            ..Default::default()
                        })
                        .collect(),
                ),
                ..Default::default()
            };

            for i in 1..modifier_list.len() {
                assert_eq!(arm_costs.compare(&constraints, i - 1, i), Ordering::Greater, "i={i}");
                assert_eq!(arm_costs.compare(&constraints, i, i - 1), Ordering::Less, "i={i}");
                assert_eq!(generic_costs.compare(&constraints, i - 1, i), Ordering::Equal);
                assert_eq!(generic_costs.compare(&constraints, i, i - 1), Ordering::Equal);
            }
        }
    }

    #[fuchsia::test]
    fn powervr_pvric() {
        let powervr_costs = UsagePixelFormatCost::new(load_powervr_cost_entries());
        let generic_costs = UsagePixelFormatCost::new(load_generic_cost_entries());

        const PIXEL_FORMATS: &[fimages2::PixelFormat] = &[
            fimages2::PixelFormat::B8G8R8A8,
            fimages2::PixelFormat::R8G8B8A8,
            fimages2::PixelFormat::R8G8B8X8,
            fimages2::PixelFormat::B8G8R8X8,
            fimages2::PixelFormat::A2R10G10B10,
            fimages2::PixelFormat::A2B10G10R10,
            fimages2::PixelFormat::R5G6B5,
        ];

        // Formats are in ascending preference order (descending cost order):
        // Linear (f64::MAX) -> PvrFbcdc16X4V14 (200.0) -> PvrFbcdc8X8V14 (100.0).
        const MODIFIER_LIST: &[fimages2::PixelFormatModifier] = &[
            fimages2::PixelFormatModifier::Linear,
            fimages2::PixelFormatModifier::PvrFbcdc16X4V14,
            fimages2::PixelFormatModifier::PvrFbcdc8X8V14,
        ];

        for &pixel_format in PIXEL_FORMATS {
            let is_x_cases: &[bool] = match pixel_format {
                fimages2::PixelFormat::B8G8R8A8 | fimages2::PixelFormat::R8G8B8A8 => &[false, true],
                _ => &[false],
            };
            for &is_x in is_x_cases {
                let constraints = fsysmem2::BufferCollectionConstraints {
                    image_format_constraints: Some(
                        MODIFIER_LIST
                            .iter()
                            .map(|&modifier| fsysmem2::ImageFormatConstraints {
                                pixel_format: Some(pixel_format),
                                pixel_format_modifier: Some(modifier),
                                is_alpha_present: if is_x { Some(false) } else { None },
                                ..Default::default()
                            })
                            .collect(),
                    ),
                    ..Default::default()
                };

                for i in 1..MODIFIER_LIST.len() {
                    assert_eq!(
                        powervr_costs.compare(&constraints, i - 1, i),
                        Ordering::Greater,
                        "pixel_format={pixel_format:?} is_x={is_x} i={i}"
                    );
                    assert_eq!(
                        powervr_costs.compare(&constraints, i, i - 1),
                        Ordering::Less,
                        "pixel_format={pixel_format:?} is_x={is_x} i={i}"
                    );
                    assert_eq!(
                        generic_costs.compare(&constraints, i - 1, i),
                        Ordering::Equal,
                        "pixel_format={pixel_format:?} is_x={is_x} i={i}"
                    );
                    assert_eq!(
                        generic_costs.compare(&constraints, i, i - 1),
                        Ordering::Equal,
                        "pixel_format={pixel_format:?} is_x={is_x} i={i}"
                    );
                }
            }
        }
    }

    #[fuchsia::test]
    fn missing_pixel_format_uses_default_cost() {
        let arm_costs = UsagePixelFormatCost::new(load_arm_cost_entries());
        let constraints = fsysmem2::BufferCollectionConstraints {
            image_format_constraints: Some(vec![
                fsysmem2::ImageFormatConstraints { pixel_format: None, ..Default::default() },
                fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::ArmAfbc32X8),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        assert_eq!(arm_costs.compare(&constraints, 0, 1), Ordering::Greater);
        assert_eq!(arm_costs.compare(&constraints, 0, 0), Ordering::Equal);
    }

    #[fuchsia::test]
    fn missing_or_nan_cost_override_does_not_clobber_valid_match() {
        let valid_entry = fsysmem2::FormatCostEntry {
            key: Some(fsysmem2::FormatCostKey {
                pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                pixel_format_modifier: Some(fimages2::PixelFormatModifier::ArmAfbc32X8),
                ..Default::default()
            }),
            cost: Some(100.0),
            ..Default::default()
        };
        let none_cost_override = fsysmem2::FormatCostEntry {
            key: valid_entry.key.clone(),
            cost: None,
            ..Default::default()
        };
        let nan_cost_override = fsysmem2::FormatCostEntry {
            key: valid_entry.key.clone(),
            cost: Some(f32::NAN),
            ..Default::default()
        };

        let costs =
            UsagePixelFormatCost::new(vec![valid_entry, none_cost_override, nan_cost_override]);
        let constraints = fsysmem2::BufferCollectionConstraints {
            image_format_constraints: Some(vec![
                fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                    ..Default::default()
                },
                fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::ArmAfbc32X8),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        // The valid cost (100.0) must still beat default Linear (f64::MAX).
        assert_eq!(costs.compare(&constraints, 0, 1), Ordering::Greater);
        assert_eq!(costs.compare(&constraints, 1, 0), Ordering::Less);
    }

    #[fuchsia::test]
    fn usage_matching_specificity_and_later_entry_tiebreak() {
        let linear_key = |usage: Option<fsysmem2::BufferUsage>| fsysmem2::FormatCostKey {
            pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
            pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
            buffer_usage_bits: usage,
            ..Default::default()
        };
        let afbc_key = |usage: Option<fsysmem2::BufferUsage>| fsysmem2::FormatCostKey {
            pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
            pixel_format_modifier: Some(fimages2::PixelFormatModifier::ArmAfbc32X8),
            buffer_usage_bits: usage,
            ..Default::default()
        };

        let make_constraints =
            |usage: fsysmem2::BufferUsage| fsysmem2::BufferCollectionConstraints {
                usage: Some(usage),
                image_format_constraints: Some(vec![
                    fsysmem2::ImageFormatConstraints {
                        pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                        pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                        ..Default::default()
                    },
                    fsysmem2::ImageFormatConstraints {
                        pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                        pixel_format_modifier: Some(fimages2::PixelFormatModifier::ArmAfbc32X8),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            };

        // 1. Entry requiring a usage bit (including `video`) is skipped when `constraints.usage`
        //    lacks that bit, and applies when it is present.
        let video_only_costs = UsagePixelFormatCost::new(vec![
            fsysmem2::FormatCostEntry {
                key: Some(linear_key(None)),
                cost: Some(500.0),
                ..Default::default()
            },
            fsysmem2::FormatCostEntry {
                key: Some(afbc_key(Some(fsysmem2::BufferUsage {
                    video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                    ..Default::default()
                }))),
                cost: Some(100.0),
                ..Default::default()
            },
        ]);
        let cpu_only = make_constraints(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ),
            ..Default::default()
        });
        // AFBC entry requires `video`, so it doesn't match `cpu_only` (cost = MAX > 500).
        assert_eq!(video_only_costs.compare(&cpu_only, 0, 1), Ordering::Less);
        let with_video = make_constraints(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ),
            video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
            ..Default::default()
        });
        // With `video` set, AFBC matches (cost = 100 < 500).
        assert_eq!(video_only_costs.compare(&with_video, 0, 1), Ordering::Greater);

        // 2. Entry matching more usage bits beats a more generic entry (regardless of order).
        let specificity_costs = UsagePixelFormatCost::new(vec![
            fsysmem2::FormatCostEntry {
                key: Some(linear_key(None)),
                cost: Some(500.0),
                ..Default::default()
            },
            // More specific AFBC entry (2 bits: vulkan + video) placed BEFORE generic AFBC entry.
            fsysmem2::FormatCostEntry {
                key: Some(afbc_key(Some(fsysmem2::BufferUsage {
                    vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_SAMPLED),
                    video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                    ..Default::default()
                }))),
                cost: Some(50.0),
                ..Default::default()
            },
            fsysmem2::FormatCostEntry {
                key: Some(afbc_key(Some(fsysmem2::BufferUsage {
                    vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_SAMPLED),
                    ..Default::default()
                }))),
                cost: Some(900.0),
                ..Default::default()
            },
        ]);
        let vulkan_and_video = make_constraints(fsysmem2::BufferUsage {
            vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_SAMPLED),
            video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
            ..Default::default()
        });
        // Specific entry (cost 50) beats generic entry (cost 900) and Linear (cost 500).
        assert_eq!(specificity_costs.compare(&vulkan_and_video, 0, 1), Ordering::Greater);

        // 3. When `shared_usage_bits_count()` ties, the later entry in `entries` wins (`>=`).
        let tiebreak_costs = UsagePixelFormatCost::new(vec![
            fsysmem2::FormatCostEntry {
                key: Some(linear_key(None)),
                cost: Some(500.0),
                ..Default::default()
            },
            // First AFBC entry matches 1 bit (`vulkan`) with cost 900.
            fsysmem2::FormatCostEntry {
                key: Some(afbc_key(Some(fsysmem2::BufferUsage {
                    vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_SAMPLED),
                    ..Default::default()
                }))),
                cost: Some(900.0),
                ..Default::default()
            },
            // Later AFBC entry also matches 1 bit (`video`) with cost 100 -> must win tie-break.
            fsysmem2::FormatCostEntry {
                key: Some(afbc_key(Some(fsysmem2::BufferUsage {
                    video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                    ..Default::default()
                }))),
                cost: Some(100.0),
                ..Default::default()
            },
        ]);
        assert_eq!(tiebreak_costs.compare(&vulkan_and_video, 0, 1), Ordering::Greater);
    }
}
