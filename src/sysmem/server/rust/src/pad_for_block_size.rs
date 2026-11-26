// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Upper-bound VMO size calculation for `ImageFormatConstraints.pad_for_block_size`.
//!
//! Setting `pad_for_block_size` with `height > 1` requires a participant to also set
//! `max_size.width` to a value less than `0xFFFF_FFFF` (and aggregated `max_size.width` must be
//! less than `0x8000_0000`, otherwise constraint aggregation fails). As long as the participant
//! sets a reasonable value for `max_size.width` considering use of blocks, that helps a lot to
//! limit space overhead of using blocks.
//!
//! In some cases a participant may set `max_size.width` to `0x7FFF_FFFF` (the highest value that
//! avoids failing aggregated constraint sanitization) and if a participant is doing that, it's
//! that participant's responsibility to know what it's doing and avoid excessive space overhead,
//! and/or that participant is why the space overhead is excessive.
//!
//! In other words, excessive VMO size is not sysmem's fault if a participant setting
//! `pad_for_block_size` is only nominally satisfying the requirement to also set `max_size.width`
//! and/or setting a `max_size.width` barely low enough to pass constraint aggregation.
//!
//! The exact worst case for `pad_for_block_size` is a bit subtle, in that the maximal amount of
//! padding beyond `BufferMemorySettings.size_bytes` does not necessarily correspond to the
//! maximally-wide image given the rest of the constraints. For example, if the maximally-wide image
//! has `min_size.height` acting to pack all pixel rows of block row 0, then a somewhat narrower
//! image with an additional top pixel row of block row 1 can require more padding beyond
//! `BufferMemorySettings.size_bytes` than the maximally-wide image (at least in some cases).
//!
//! Adding a future constraint can only decrease the number of actually-needed padding bytes, since
//! if we find the maximal presumed-needed padding bytes without that future constraint we can only
//! get presumed-needed padding bytes greater than or equal to actually-needed padding bytes. The
//! same goes for currently-existing constraints that we don't take into account below, as a
//! less-constrained worst case is only ever at least as bad as a more-constrained worst case. In
//! short, this upper bound calculation may over-allocate somewhat without causing any big problems.
//! This upper-bound calculation should take into consideration all the constraints that can serve
//! to significantly decrease presumed-needed padding bytes, and since actually-needed padding bytes
//! <= upper-bound padding bytes (assuming the calculation below is correct of course), we'll be ok
//! in terms of participants not faulting or doing out-of-bounds DMA, and ok-enough on space
//! overhead.
//!
//! We intentionally avoid taking every potentially-somewhat-helpful constraint into consideration
//! in this calculation, as it's not necessary to avoid faults or out-of-bounds DMA, nor is it
//! necessarily worth extra code complexity to save a small percent of space; correctness in terms
//! of not faulting and not doing out of bounds DMA does not require every constraint to be
//! considered.
//!
//! Not all candidate images in this computation are necessarily "real" in the sense of actually
//! being allowed by all the constraints. See `image_format::constraints_to_image_format` for a
//! utility function that is authoritative in terms of taking all constraints into account other
//! than `BufferMemorySettings.size_bytes`, but requires an input width and height as parameters and
//! can fail if that width and height aren't possible given the constraints. See also
//! `image_format::image_size` and `BufferMemorySettings.size_bytes`. In particular, it's not
//! necessarily indicative of a bug in this code if `constraints_to_image_format` would reject a
//! hypothetical image under consideration in the computation below.
//!
//! Checking an image of maximal width given minimum allowed image height and `max_size.width`, but
//! then treating only the rows required by `size_alignment.height` as present in the
//! non-block-aligned height, and checking the next-widest (in blocks) height (and taking the max),
//! is sufficient to get an upper bound on the difference between `image_format::image_size()` with
//! full blocks minus `image_format::image_size()` with partial blocks across all allowed
//! non-block-aligned widths and heights. Rough sketch of why:
//! * Elsewhere we enforce that `bytes_per_row_divisor` is at least the block width times
//!   `stride_bytes_per_width_pixel`. We do this because (a) this avoids handling things differently
//!   for block-using participants that intend to write vs. block-using participants that only need
//!   to read, (b) this allows us to use `image_size` of block-aligned-up image dimensions minus the
//!   `image_size` of the non-block-aligned-up image to compute the padding for a particular
//!   non-block-aligned-up width and height, and (c) this along with the next bullet makes it not
//!   possible to create a situation where a large height and small width requires more padding than
//!   large width and small height.
//! * All foreseeable formats (including tiled formats) are more row major than they are column
//!   major. This isn't to say that tiled formats are necessarily one or the other within each tile,
//!   but to any degree that `image_size` cares, all formats are row major.
//! * The "best" way for block usage to "waste" the most space is for the rows to be as wide as
//!   possible, and for as many extra rows as possible to be needed.
//! * `min_size.height` along with `BufferMemorySettings.size_bytes` can potentially act as the
//!   most-restrictive clamp on the maximum width of the non-block-aligned images.
//! * `max_size.width` can potentially act as the most-restrictive clamp on the maximum width of the
//!   non-block-aligned images.
//! * If a tiled format has metadata that is much larger per row of tiles than per column of tiles,
//!   and `pad_for_block_size` is > 1 tile in height, then checking one additional image size that's
//!   maximal height would be sufficient to cover that. Normally this will be computed as less
//!   padding than the large width case(s), but at least hypothetically it could result in more
//!   given a format that has a lot of per-row overhead.
//!
//! As a refinement, we check two image sizes around max width: one where we allow `min_size.height`
//! to populate pixel rows (along with `size_alignment.height`), and then move to the next block row
//! greater than that which is permitted by `size_alignment.height`, populating the minimum number
//! of pixel rows of that block row permitted by `size_alignment.height`, taking block-aligned
//! `image_size()` minus non-block-aligned `image_size()` as the extra padding needed, and taking
//! the max across those candidates. This can save more than one block of space.
//!
//! At least for now, we only allow `pad_for_block_size` for single-plane non-tiled formats. Re.
//! other cases, the main issues are:
//! * Potential for a tiled format to have aspects of the overall layout which can't be made
//!   transparent to other participants, requiring `ImageFormat.size` aligned up to a tile boundary
//!   to be the tile-aligned size used by all participants to find pixel data, even those
//!   participants using blocks that otherwise could be larger than a tile in one or both width and
//!   height. Instead a participant using blocks bigger than tile size in either direction needs to
//!   set `size_alignment` width and height to at least the block size in each dimension (at least
//!   for now). A participant using block size less than or equal to tile size can just notice this
//!   and not set `pad_for_block_size` because the effective size will already contain complete
//!   blocks.
//! * Similarly, for multi-plane linear formats, the offset to the start of plane 1 is calculated
//!   based on `ImageFormat.bytes_per_row` and `ImageFormat.size.height`. There's no way to make a
//!   participant's use of blocks transparent to other participants in this case because sufficient
//!   space after the last row of plane 0 needs to exist before plane 1, or block writes near the
//!   bottom of plane 0 will corrupt the top of plane 1. For this reason, a producer using blocks
//!   really needs the space after plane 0 to exist, or needs to guarantee that all writes to the
//!   top of plane 1 will occur after writes to the bottom of plane 0. In contrast a consumer using
//!   blocks could relatively easily tolerate lack of space after plane 0. As these usages of blocks
//!   are more subtle, for now we don't support them, partly so the doc comments on
//!   `pad_for_block_size` can be more clear.

use crate::logging::ComplainFn;
use crate::utils::{check_round_down_u64, check_round_up_u64};
use fidl_fuchsia_images2 as fimages2;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_sysmem2 as fsysmem2;
use std::panic::Location;

#[track_caller]
fn report(complain: ComplainFn<'_>, level: log::Level, msg: &str) {
    complain(Location::caller(), level, msg);
}

#[allow(clippy::too_many_arguments)]
fn accumulate_max_padding_bytes_from_height_lower_bound(
    height_lower_bound: u64,
    block_size: fmath::SizeU,
    buffer_settings_size_bytes: u64,
    stride_bytes_per_width_pixel: u64,
    bytes_per_row_per_block: u64,
    constraints: &fsysmem2::ImageFormatConstraints,
    constraints_for_block_aligned: &fsysmem2::ImageFormatConstraints,
    max_padding_bytes_so_far: &mut u64,
    complain: ComplainFn<'_>,
) -> Result<(), ()> {
    let block_size_width = u64::from(block_size.width);
    let block_size_height = u64::from(block_size.height);
    let constraints_min_size_width = u64::from(constraints.min_size.unwrap().width);
    let constraints_max_size_width = u64::from(constraints.max_size.unwrap().width);
    let constraints_size_alignment_width = u64::from(constraints.size_alignment.unwrap().width);
    let constraints_size_alignment_height = u64::from(constraints.size_alignment.unwrap().height);
    let constraints_max_bytes_per_row = u64::from(constraints.max_bytes_per_row.unwrap());
    let constraints_bytes_per_row_divisor = u64::from(constraints.bytes_per_row_divisor.unwrap());

    // in pixels
    let mut max_width_upper_bound: u64 = 0xFFFF_FFFF;

    // Max width based on `height_lower_bound`, space within `buffer_settings_size_bytes`, and
    // `bytes_per_row_divisor`.
    let rows_bytes =
        buffer_settings_size_bytes.checked_div(height_lower_bound).ok_or_else(|| {
            report(
                complain,
                log::Level::Warn,
                "buffer_settings_size_bytes / height_lower_bound failed",
            )
        })?;
    let max_bytes_per_row_upper_bound =
        check_round_down_u64(rows_bytes, constraints_bytes_per_row_divisor).ok_or_else(|| {
            report(complain, log::Level::Warn, "max_bytes_per_row_upper_bound invalid")
        })?;
    let max_width_from_size =
        max_bytes_per_row_upper_bound.checked_div(stride_bytes_per_width_pixel).ok_or_else(
            || report(complain, log::Level::Warn, "stride_bytes_per_width_pixel is zero"),
        )?;
    max_width_upper_bound = max_width_upper_bound.min(max_width_from_size);

    // Account for `max_size.width`.
    max_width_upper_bound = max_width_upper_bound.min(constraints_max_size_width);

    // Account for `max_bytes_per_row`.
    let aligned_max_bpr =
        check_round_down_u64(constraints_max_bytes_per_row, constraints_bytes_per_row_divisor)
            .ok_or_else(|| report(complain, log::Level::Warn, "aligned_max_bpr invalid"))?;
    let max_width_from_bpr = aligned_max_bpr
        .checked_div(stride_bytes_per_width_pixel)
        .ok_or_else(|| report(complain, log::Level::Warn, "max_width_from_bpr invalid"))?;
    max_width_upper_bound = max_width_upper_bound.min(max_width_from_bpr);

    // Account for `size_alignment.width`.
    max_width_upper_bound =
        check_round_down_u64(max_width_upper_bound, constraints_size_alignment_width).ok_or_else(
            || report(complain, log::Level::Warn, "max_width_upper_bound alignment failed"),
        )?;

    if max_width_upper_bound < constraints_min_size_width {
        // If this `height_lower_bound` can't satisfy `min_size.width`, this `height_lower_bound`
        // isn't actually possible; this is still a success case, but doesn't influence
        // `max_padding_bytes_so_far`.
        return Ok(());
    }

    assert_eq!(height_lower_bound % constraints_size_alignment_height, 0);
    debug_assert!(max_width_upper_bound <= constraints_max_size_width);
    assert_eq!(max_width_upper_bound % constraints_size_alignment_width, 0);
    // At this point `max_width_upper_bound` is allowed to still be an over-estimate due to
    // constraints not taken into account above, but is not allowed to be an under-estimate; also,
    // the above must not take `block_size` into account, as `max_width_upper_bound` at this point
    // is an upper bound on what other non-block-using participants will think can fit within
    // `buffer_settings_size_bytes` and the constraints.

    // We don't need to worry about partial right-most block occupancy in terms of width, because
    // `bytes_per_row_divisor` will already cause the non-block-aligned-up `image_size` to see the
    // complete block width.
    assert!(constraints_bytes_per_row_divisor >= bytes_per_row_per_block);
    assert_eq!(constraints_bytes_per_row_divisor % bytes_per_row_per_block, 0);

    // This width and height may not actually be possible per `constraints.max_*` fields, but we can
    // still use it to derive an upper-bound on the amount of padding needed.
    let max_width_u32 = u32::try_from(max_width_upper_bound)
        .map_err(|_| report(complain, log::Level::Warn, "max_width_upper_bound exceeds u32"))?;
    let height_u32 = u32::try_from(height_lower_bound)
        .map_err(|_| report(complain, log::Level::Warn, "height_lower_bound exceeds u32"))?;

    let non_block_aligned_format =
        match image_format::constraints_to_image_format(constraints, max_width_u32, height_u32) {
            Ok(fmt) => fmt,
            Err(_) => {
                // Success is expected because we clamped width/height to `min_*`/`max_*` and
                // alignment; this debug assertion catches any issues from adding additional
                // constraints not yet accounted for here or in the unit tests.
                debug_assert!(false, "constraints_to_image_format failed for non-block-aligned");
                report(complain, log::Level::Warn, "non_block_aligned_format failed");
                return Err(());
            }
        };

    let block_aligned_width = check_round_up_u64(max_width_upper_bound, block_size_width)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| {
            report(complain, log::Level::Warn, "block_aligned_width invalid/overflow")
        })?;
    let block_aligned_height = check_round_up_u64(height_lower_bound, block_size_height)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| {
            report(complain, log::Level::Warn, "block_aligned_height invalid/overflow")
        })?;

    let block_aligned_format = match image_format::constraints_to_image_format(
        constraints_for_block_aligned,
        block_aligned_width,
        block_aligned_height,
    ) {
        Ok(fmt) => fmt,
        Err(_) => {
            debug_assert!(false, "constraints_to_image_format failed for block-aligned");
            report(complain, log::Level::Warn, "block_aligned_format failed");
            return Err(());
        }
    };

    let image_bytes_non_block_aligned = image_format::image_size(&non_block_aligned_format)
        .map_err(|_| report(complain, log::Level::Warn, "image_bytes_non_block_aligned invalid"))?;
    let image_bytes_block_aligned = image_format::image_size(&block_aligned_format)
        .map_err(|_| report(complain, log::Level::Warn, "image_bytes_block_aligned invalid"))?;

    if image_bytes_block_aligned < image_bytes_non_block_aligned {
        // This is unexpected / supposed to be impossible.
        let log_image_format = |complain: ComplainFn<'_>, fmt: &fimages2::ImageFormat| {
            report(
                complain,
                log::Level::Error,
                &format!("  pixel_format: {}", fmt.pixel_format.unwrap().into_primitive()),
            );
            report(
                complain,
                log::Level::Error,
                &format!(
                    "  pixel_format_modifier: {:#x}",
                    fmt.pixel_format_modifier.unwrap().into_primitive()
                ),
            );
            let size = fmt.size.unwrap();
            report(
                complain,
                log::Level::Error,
                &format!("  size: {{{}, {}}}", size.width, size.height),
            );
            report(
                complain,
                log::Level::Error,
                &format!("  bytes_per_row: {}", fmt.bytes_per_row.unwrap()),
            );
        };
        report(complain, log::Level::Error, "non_block_aligned_format:");
        log_image_format(complain, &non_block_aligned_format);
        report(complain, log::Level::Error, "block_aligned_format:");
        log_image_format(complain, &block_aligned_format);
        debug_assert!(
            image_bytes_block_aligned >= image_bytes_non_block_aligned,
            " -- {image_bytes_block_aligned} {image_bytes_non_block_aligned}"
        );
        return Err(());
    }

    let padding_bytes = image_bytes_block_aligned - image_bytes_non_block_aligned;
    *max_padding_bytes_so_far = (*max_padding_bytes_so_far).max(padding_bytes);
    Ok(())
}

/// Computes an upper bound on the VMO size in bytes needed so that a participant accessing in
/// blocks of `pad_for_block_size` will never access past the end of the VMO.
///
/// The result is at least one more than the offset of the last byte that a participant accessing in
/// blocks of `pad_for_block_size` will ever access, given the `buffer_settings_size_bytes`
/// constraint on `image_format::image_size` and `constraints`. The return value is only required to
/// be a reasonably tight upper bound, not the minimum value that satisfies the requirement.
///
/// This isn't expected to fail outside of adversarial client behavior (and in tests). If this
/// fails, it's fine for the caller to log a lot at ERROR. For unit testing it's better if this
/// function (and code called by this function) doesn't itself log directly and instead reports via
/// `complain`.
///
/// If you're considering making this a tighter upper bound, be careful not to make it way more
/// complicated or way slower.
///
/// When `pad_for_block_size.height == 1`, returns `buffer_settings_size_bytes` unchanged, since
/// `bytes_per_row_divisor` already aligns every row to a full block width.
///
/// # Panics
/// Caller must pass already-sanitized/normalized constraints with `pad_for_block_size`,
/// `pixel_format` (`!= DoNotCare`), `pixel_format_modifier` (`!= DoNotCare`), `min_size`,
/// `max_size` (`width <= 0xFFFF_FFFE` when `pad_for_block_size.height > 1`), `size_alignment`,
/// `max_bytes_per_row`, and `bytes_per_row_divisor` (a multiple of and
/// `>= stride_bytes_per_width_pixel * block_width`) all populated, and `pixel_format_and_modifiers`
/// empty/`None`.
pub fn padded_size_from_block_size(
    constraints: &fsysmem2::ImageFormatConstraints,
    buffer_settings_size_bytes: u64,
    complain: ComplainFn<'_>,
) -> Result<u64, ()> {
    debug_assert!(constraints.pad_for_block_size.is_some());
    let pad_for_block_size = constraints.pad_for_block_size.unwrap();
    let block_size_width = u64::from(pad_for_block_size.width);
    let block_size_height = u64::from(pad_for_block_size.height);

    debug_assert!(constraints.pixel_format.is_some());
    debug_assert!(constraints.pixel_format_modifier.is_some());
    debug_assert!(
        constraints.pixel_format_and_modifiers.as_ref().is_none_or(|list| list.is_empty())
    );
    debug_assert_ne!(constraints.pixel_format, Some(fimages2::PixelFormat::DoNotCare));
    debug_assert_ne!(
        constraints.pixel_format_modifier,
        Some(fimages2::PixelFormatModifier::DoNotCare)
    );
    debug_assert!(constraints.min_size.is_some());
    let constraints_min_size_height = u64::from(constraints.min_size.unwrap().height);
    debug_assert!(constraints.max_size.is_some());
    let constraints_max_size = constraints.max_size.unwrap();
    let constraints_max_size_width = u64::from(constraints_max_size.width);
    let constraints_max_size_height = u64::from(constraints_max_size.height);
    debug_assert!(constraints.size_alignment.is_some());
    let constraints_size_alignment_height = u64::from(constraints.size_alignment.unwrap().height);
    debug_assert!(constraints.max_bytes_per_row.is_some());

    let pixel_format_and_modifier =
        sysmem_version::pixel_format_and_modifier_from_constraints(constraints)
            .ok_or_else(|| report(complain, log::Level::Warn, "missing pixel_format"))?;
    let stride_bytes_per_width_pixel = u64::from(
        image_format::stride_bytes_per_width_pixel(&pixel_format_and_modifier)
            .map_err(|_| report(complain, log::Level::Warn, "unsupported pixel format"))?,
    );
    let bytes_per_row_per_block = stride_bytes_per_width_pixel
        .checked_mul(block_size_width)
        .ok_or_else(|| report(complain, log::Level::Warn, "bytes_per_row_per_block overflow"))?;

    debug_assert!(constraints.bytes_per_row_divisor.is_some());
    let constraints_bytes_per_row_divisor = u64::from(constraints.bytes_per_row_divisor.unwrap());
    assert!(constraints_bytes_per_row_divisor >= bytes_per_row_per_block);
    assert_eq!(constraints_bytes_per_row_divisor % bytes_per_row_per_block, 0);
    if block_size_height == 1 {
        // When `block_size_height == 1`, `bytes_per_row_divisor` already aligns every row to a
        // full block width, so no extra vertical padding beyond `buffer_settings_size_bytes` is
        // required (and `max_size.width == u32::MAX` is permitted by `fuchsia.sysmem2`).
        return Ok(buffer_settings_size_bytes);
    }
    // The lower `max_size.width` specified by the client, the tighter the bound on max width below.
    assert!(constraints_max_size_width <= 0xFFFF_FFFE);

    // Intentional clone: `constraints_for_block_aligned` removes upper bounds so we can call
    // `image_format::constraints_to_image_format` for widths and heights aligned up to block size
    // without hitting caps defined by `max_*` constraint fields.
    let mut constraints_for_block_aligned = constraints.clone();
    constraints_for_block_aligned.max_size = None;
    constraints_for_block_aligned.max_bytes_per_row = None;
    constraints_for_block_aligned.max_width_times_height = None;
    // The official size will still satisfy `size_alignment`, but the padding for
    // `pad_for_block_size` is just padding, so the padding-for-blocks calculation can align up to
    // block size as part of its computation without the block size needing to be <=
    // `size_alignment`.
    constraints_for_block_aligned.size_alignment = None;

    let mut max_padding_so_far: u64 = 0;

    // First, the widest image.
    //
    // The "widest image" is an image with width >= max achievable width given constraints and
    // `buffer_settings_size_bytes`, and height <= min achievable height.
    let min_height_lower_bound =
        check_round_up_u64(constraints_min_size_height, constraints_size_alignment_height)
            .filter(|&v| v <= u64::from(u32::MAX))
            .ok_or_else(|| {
                report(complain, log::Level::Warn, "min_height_lower_bound invalid or > u32::MAX")
            })?;
    debug_assert!(min_height_lower_bound >= constraints_min_size_height);
    assert_eq!(min_height_lower_bound % constraints_size_alignment_height, 0);
    // At this point `min_height_lower_bound` is allowed to be an under-estimate, but not an
    // over-estimate.

    if accumulate_max_padding_bytes_from_height_lower_bound(
        min_height_lower_bound,
        pad_for_block_size,
        buffer_settings_size_bytes,
        stride_bytes_per_width_pixel,
        bytes_per_row_per_block,
        constraints,
        &constraints_for_block_aligned,
        &mut max_padding_so_far,
        complain,
    )
    .is_err()
    {
        report(
            complain,
            log::Level::Warn,
            "accumulate_max_padding_bytes_from_height_lower_bound() failed (min height)",
        );
        return Err(());
    }
    // `max_padding_so_far` can still be 0 here if the max width has the last block row fully
    // populated with valid pixels; this is among the reasons the next-widest block exists below.

    // Second, next-widest (in blocks) image.
    //
    // The "next-widest (in blocks) image" is the image with a new height greater than
    // `min_height_lower_bound`, where the new height is the lowest height in a block after
    // `min_height_lower_bound`'s last block and permitted by `size_alignment.height`, such that
    // padding calculated here is an upper bound assuming the new height. However, this new height
    // may not be possible given other constraints, in which case
    // `accumulate_max_padding_bytes_from_height_lower_bound` may return `Ok(())` without touching
    // `max_padding_so_far`.
    {
        // This gets to the last pixel row of the last occupied block, then to the base row of that
        // block, then to the base of row 0 of the next block, then adds 1 to count that row. The
        // next step rounds up to the lowest actually-available count of rows per
        // `constraints_size_alignment_height`.
        let second_lowest_height_lower_bound = min_height_lower_bound
            .checked_sub(1)
            .and_then(|v| check_round_down_u64(v, block_size_height))
            .and_then(|v| v.checked_add(block_size_height))
            .and_then(|v| v.checked_add(1))
            .and_then(|v| check_round_up_u64(v, constraints_size_alignment_height))
            .filter(|&v| v <= u64::from(u32::MAX))
            .ok_or_else(|| {
                report(
                    complain,
                    log::Level::Warn,
                    "second_lowest_height_lower_bound invalid or > u32::MAX",
                )
            })?;

        // We won't always have a second height to try, if the second height would exceed
        // `max_size.height`.
        if second_lowest_height_lower_bound <= constraints_max_size_height
            && accumulate_max_padding_bytes_from_height_lower_bound(
                second_lowest_height_lower_bound,
                pad_for_block_size,
                buffer_settings_size_bytes,
                stride_bytes_per_width_pixel,
                bytes_per_row_per_block,
                constraints,
                &constraints_for_block_aligned,
                &mut max_padding_so_far,
                complain,
            )
            .is_err()
        {
            report(
                complain,
                log::Level::Warn,
                "accumulate_max_padding_bytes_from_height_lower_bound() failed (second height)",
            );
            return Err(());
        }
    }

    // Since we only currently support linear single-plane formats for now, we can stop here.
    // For linear single-plane images the max-height / next-tallest steps aren't necessary because
    // extra rows cost more padding than extra columns, given that `bytes_per_row` is already
    // included in the non-block-aligned image size in bytes.

    buffer_settings_size_bytes
        .checked_add(max_padding_so_far)
        .ok_or_else(|| report(complain, log::Level::Warn, "result overflow"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::mute_complain;
    use crate::utils::{check_round_up_u32, checked_lcm_u32};
    use rand::rngs::StdRng;
    use rand::{RngExt as _, SeedableRng as _};
    use std::time::{Duration, Instant};

    fn complain_to_stderr(location: &'static Location<'static>, level: log::Level, message: &str) {
        eprintln!(
            "{}:{} severity: {} message: {}",
            location.file(),
            location.line(),
            level,
            message
        );
    }

    const NON_TILED_SINGLE_PLANE_FORMATS: &[fimages2::PixelFormat] = &[
        fimages2::PixelFormat::R8G8B8A8,
        fimages2::PixelFormat::R8G8B8X8,
        fimages2::PixelFormat::B8G8R8A8,
        fimages2::PixelFormat::B8G8R8X8,
        fimages2::PixelFormat::B8G8R8,
        fimages2::PixelFormat::R5G6B5,
        fimages2::PixelFormat::R3G3B2,
        fimages2::PixelFormat::R2G2B2X2,
        fimages2::PixelFormat::L8,
        fimages2::PixelFormat::R8,
        fimages2::PixelFormat::R8G8,
        fimages2::PixelFormat::A2R10G10B10,
        fimages2::PixelFormat::A2B10G10R10,
        fimages2::PixelFormat::R8G8B8,
        fimages2::PixelFormat::Yuy2,
    ];

    // Leave this comment and test first please.
    //
    // As a motivating example, consider a participant specifying `PixelFormat.R8G8B8A8` and
    // `min_size` {450, 450} and `max_size` {450, 450}, with `bytes_per_row_divisor` of 64. For this
    // example, let's assume the aggregated `bytes_per_row_divisor` is also 64, resulting in
    // `bytes_per_row` of 1856. For this participant, when reading and/or writing a
    // (`PixelFormatModifier.Linear`) pixel (typically as part of a larger operation targeting other
    // pixels also), this participant needs to access a whole aligned 4x4 "pixel" block at a time
    // (for valid performance reasons), even if some of those "pixels" are not specifically
    // targeted, and even if some of those "pixels" are not actually located within the image's
    // `fuchsia.images2.ImageFormat.size`, and even if some of those "pixels" have their data stored
    // at offsets that are beyond the image's size in bytes as calculated by
    // `image_format::image_size`.
    //
    // Some padding bytes are needed, and the number of padding bytes needed depends on the
    // aggregated constraints as influenced by other participants. No other non-pad-requesting
    // participant needs to treat the buffer as being larger than 1856x450 bytes. Only sysmem and
    // the participant with the 4x4 block access constraint need to know about the participant's
    // aligned 4x4 block padding constraint.
    //
    // In this example, the 4x4 block access participant needs to access additional "pixels" to the
    // right of and below the 450x450 image (450/4 is 112.5). In particular, the last byte of the
    // bottom right "pixel" of the bottom right 4x4 block is the last byte this participant needs to
    // be able to access, implying a minimum VMO size that's at least the offset of the last byte of
    // that pixel plus one. This way, all the participant's 4x4 "pixel" block accesses will be
    // within the buffer VMO's size, but not necessarily within the
    // `BufferMemorySettings.size_bytes` which does not include padding bytes flowing from `pad_*`
    // constraints. Specifically, the last byte of the bottom-right image pixel at x y 449 449 is in
    // 4KiB page 203. That image pixel is in an aligned 4x4 block whose bottom-right "pixel" has x y
    // 451 451. The last byte of "pixel" at x y 451 451 is in 4KiB page 204. For this reason sysmem
    // will make sure the VMO size is at least 205 4KiB pages, and will set
    // `BufferMemorySettings.size_bytes` to 1856x450 bytes.
    #[fuchsia::test]
    fn page_for_padding_would_be_provided() {
        // Intentionally not using `zx::system_get_page_size()`; this test isn't about the system
        // page size, but ensuring sufficient space when using blocks implies more space needed.
        const PAGE_SIZE: u64 = 4 * 1024;
        const WIDTH: u32 = 450;
        const HEIGHT: u32 = 450;
        const BYTES_PER_PIXEL: u64 = 4;
        const BYTES_PER_ROW_DIVISOR: u32 = 64;

        let mut image_constraints = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
            min_size: Some(fmath::SizeU { width: WIDTH, height: HEIGHT }),
            max_size: Some(fmath::SizeU { width: WIDTH, height: HEIGHT }),
            bytes_per_row_divisor: Some(BYTES_PER_ROW_DIVISOR),
            // `padded_size_from_block_size` can assert these are already set.
            size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            max_bytes_per_row: Some(0xFFFF_FFFF),
            ..Default::default()
        };

        let image_format =
            image_format::constraints_to_image_format(&image_constraints, WIDTH, HEIGHT).unwrap();

        // Given constraints above, this is what goes into `BufferMemorySettings.size_bytes`.
        let without_blocks_bytes = image_format::image_size(&image_format).unwrap();
        let expected_without_blocks_bytes = check_round_up_u64(
            BYTES_PER_PIXEL * u64::from(WIDTH),
            u64::from(BYTES_PER_ROW_DIVISOR),
        )
        .unwrap()
            * u64::from(HEIGHT);
        assert_eq!(expected_without_blocks_bytes, without_blocks_bytes);
        let buffer_settings_size_bytes = without_blocks_bytes;

        const BLOCK_SIZE: fmath::SizeU = fmath::SizeU { width: 4, height: 4 };
        image_constraints.pad_for_block_size = Some(BLOCK_SIZE);
        let with_blocks_bytes = padded_size_from_block_size(
            &image_constraints,
            buffer_settings_size_bytes,
            &mut complain_to_stderr,
        )
        .unwrap();

        let pages_without_blocks =
            check_round_up_u64(without_blocks_bytes, PAGE_SIZE).unwrap() / PAGE_SIZE;
        let pages_with_blocks =
            check_round_up_u64(with_blocks_bytes, PAGE_SIZE).unwrap() / PAGE_SIZE;

        assert_eq!(204, pages_without_blocks);
        // While `padded_size_from_block_size` in general is only guaranteed to be an upper bound,
        // when `min_size == max_size`, it's an exact answer, at least given the specific
        // constraints set above and no future-added constraints set.
        assert_eq!(205, pages_with_blocks);
    }

    #[fuchsia::test]
    fn block_height_only_padding() {
        const WIDTH: u32 = 450;
        const HEIGHT: u32 = 450;
        const BYTES_PER_ROW_DIVISOR: u32 = 64;
        let mut image_constraints = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
            min_size: Some(fmath::SizeU { width: WIDTH, height: HEIGHT }),
            max_size: Some(fmath::SizeU { width: WIDTH, height: HEIGHT }),
            bytes_per_row_divisor: Some(BYTES_PER_ROW_DIVISOR),
            size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            max_bytes_per_row: Some(0xFFFF_FFFF),
            ..Default::default()
        };

        let image_format =
            image_format::constraints_to_image_format(&image_constraints, WIDTH, HEIGHT).unwrap();
        let buffer_settings_size_bytes = image_format::image_size(&image_format).unwrap();

        image_constraints.pad_for_block_size = Some(fmath::SizeU { width: 1, height: 4 });
        let with_blocks_bytes = padded_size_from_block_size(
            &image_constraints,
            buffer_settings_size_bytes,
            &mut complain_to_stderr,
        )
        .unwrap();

        const EXPECTED_WITH_BLOCKS_BYTES: u64 = 1856 * 452;
        assert_eq!(EXPECTED_WITH_BLOCKS_BYTES, with_blocks_bytes);
    }

    #[fuchsia::test]
    fn min_size_only_gives_exact_answer() {
        // When no extra `buffer_settings_size_bytes` is created by any other constraint other than
        // what's needed by `min_size`, the answer from `padded_size_from_block_size` will be
        // exactly what's needed by `min_size`.
        const PAGE_SIZE: u64 = 4 * 1024;
        const WIDTH: u32 = 450;
        const HEIGHT: u32 = 450;
        const BYTES_PER_PIXEL: u64 = 4;
        const BYTES_PER_ROW_DIVISOR: u32 = 64;

        let mut image_constraints = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
            min_size: Some(fmath::SizeU { width: WIDTH, height: HEIGHT }),
            // `pad_for_block_size` requires max width < `0xFFFF_FFFF`; here we constrain only with
            // `BufferMemorySettings.size_bytes`.
            max_size: Some(fmath::SizeU { width: 0xFFFF_FFFE, height: 0xFFFF_FFFF }),
            bytes_per_row_divisor: Some(BYTES_PER_ROW_DIVISOR),
            size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            max_bytes_per_row: Some(0xFFFF_FFFF),
            ..Default::default()
        };

        let image_format =
            image_format::constraints_to_image_format(&image_constraints, WIDTH, HEIGHT).unwrap();
        let without_blocks_bytes = image_format::image_size(&image_format).unwrap();
        let expected_without_blocks_bytes = check_round_up_u64(
            BYTES_PER_PIXEL * u64::from(WIDTH),
            u64::from(BYTES_PER_ROW_DIVISOR),
        )
        .unwrap()
            * u64::from(HEIGHT);
        assert_eq!(expected_without_blocks_bytes, without_blocks_bytes);
        let buffer_settings_size_bytes = without_blocks_bytes;

        const BLOCK_SIZE: fmath::SizeU = fmath::SizeU { width: 4, height: 4 };
        image_constraints.pad_for_block_size = Some(BLOCK_SIZE);
        let with_blocks_bytes = padded_size_from_block_size(
            &image_constraints,
            buffer_settings_size_bytes,
            &mut complain_to_stderr,
        )
        .unwrap();

        let pages_without_blocks =
            check_round_up_u64(without_blocks_bytes, PAGE_SIZE).unwrap() / PAGE_SIZE;
        let pages_with_blocks =
            check_round_up_u64(with_blocks_bytes, PAGE_SIZE).unwrap() / PAGE_SIZE;
        assert_eq!(204, pages_without_blocks);
        assert_eq!(205, pages_with_blocks);

        let mut blocks_image_format = image_format;
        let size = blocks_image_format.size.as_mut().unwrap();
        size.width = check_round_up_u32(size.width, BLOCK_SIZE.width).unwrap();
        size.height = check_round_up_u32(size.height, BLOCK_SIZE.height).unwrap();
        let with_blocks_bytes_expected = image_format::image_size(&blocks_image_format).unwrap();
        assert_eq!(with_blocks_bytes_expected, with_blocks_bytes);
    }

    #[fuchsia::test]
    fn min_size_height_set_limits_vmo_bytes_overhead() {
        const WIDTH: u32 = 450;
        // Have `min_size.height` fully populate a block row with valid pixels to exercise the
        // second-widest candidate in `padded_size_from_block_size`.
        const HEIGHT: u32 = 452; // round_up(450, 4)
        const BYTES_PER_PIXEL: u64 = 4;
        const BYTES_PER_ROW_DIVISOR: u32 = 64;

        let mut image_constraints = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
            min_size: Some(fmath::SizeU { width: 1, height: HEIGHT }),
            max_size: Some(fmath::SizeU { width: 0xFFFF_FFFE, height: 0xFFFF_FFFF }),
            bytes_per_row_divisor: Some(BYTES_PER_ROW_DIVISOR),
            size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            max_bytes_per_row: Some(0xFFFF_FFFF),
            ..Default::default()
        };

        let image_format =
            image_format::constraints_to_image_format(&image_constraints, WIDTH, HEIGHT).unwrap();
        let without_blocks_bytes = image_format::image_size(&image_format).unwrap();
        let expected_without_blocks_bytes = check_round_up_u64(
            BYTES_PER_PIXEL * u64::from(WIDTH),
            u64::from(BYTES_PER_ROW_DIVISOR),
        )
        .unwrap()
            * u64::from(HEIGHT);
        assert_eq!(expected_without_blocks_bytes, without_blocks_bytes);

        const BLOCK_SIZE: fmath::SizeU = fmath::SizeU { width: 4, height: 4 };
        image_constraints.pad_for_block_size = Some(BLOCK_SIZE);
        let with_blocks_bytes = padded_size_from_block_size(
            &image_constraints,
            without_blocks_bytes,
            &mut complain_to_stderr,
        )
        .unwrap();

        // `with_blocks_bytes` must strictly exceed the block-aligned size of the 450x450 image
        // because smaller-height/wider-width images with the same `without_blocks_bytes` require
        // more block-padding rows at the bottom.
        let mut blocks_image_format = image_format;
        let size = blocks_image_format.size.as_mut().unwrap();
        size.width = check_round_up_u32(size.width, BLOCK_SIZE.width).unwrap();
        size.height = check_round_up_u32(size.height, BLOCK_SIZE.height).unwrap();
        let with_blocks_bytes_gt_this = image_format::image_size(&blocks_image_format).unwrap();
        assert!(with_blocks_bytes > with_blocks_bytes_gt_this);

        // Simple loose upper bound (one extra block-row of the 450x450 width) to avoid duplicating
        // the production math under test.
        blocks_image_format.size.as_mut().unwrap().height += BLOCK_SIZE.height;
        let with_blocks_bytes_lt_this = image_format::image_size(&blocks_image_format).unwrap();
        assert!(with_blocks_bytes < with_blocks_bytes_lt_this);

        // Anti-regression guard against padding overhead growing unexpectedly (observed ~1.0063).
        let ratio = (with_blocks_bytes as f64) / (without_blocks_bytes as f64);
        assert!(ratio <= 1.0065, "block_padded_over_not_padded: {ratio}");
    }

    #[fuchsia::test]
    fn size_alignment_height_set_limits_vmo_bytes_overhead() {
        const WIDTH: u32 = 450;
        const HEIGHT: u32 = 450;
        const BYTES_PER_PIXEL: u64 = 4;
        const BYTES_PER_ROW_DIVISOR: u32 = 64;
        const SIZE_ALIGNMENT_HEIGHT: u32 = 2;

        let mut image_constraints = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
            min_size: Some(fmath::SizeU { width: 1, height: 1 }),
            required_max_size_list: Some(vec![fmath::SizeU { width: WIDTH, height: HEIGHT }]),
            max_size: Some(fmath::SizeU { width: 0xFFFF_FFFE, height: 0xFFFF_FFFF }),
            bytes_per_row_divisor: Some(BYTES_PER_ROW_DIVISOR),
            size_alignment: Some(fmath::SizeU { width: 1, height: SIZE_ALIGNMENT_HEIGHT }),
            max_bytes_per_row: Some(0xFFFF_FFFF),
            ..Default::default()
        };

        let image_format =
            image_format::constraints_to_image_format(&image_constraints, WIDTH, HEIGHT).unwrap();
        let without_blocks_bytes = image_format::image_size(&image_format).unwrap();
        let expected_without_blocks_bytes = check_round_up_u64(
            BYTES_PER_PIXEL * u64::from(WIDTH),
            u64::from(BYTES_PER_ROW_DIVISOR),
        )
        .unwrap()
            * u64::from(HEIGHT);
        assert_eq!(expected_without_blocks_bytes, without_blocks_bytes);

        const BLOCK_SIZE: fmath::SizeU = fmath::SizeU { width: 4, height: 4 };
        assert!(BLOCK_SIZE.height > SIZE_ALIGNMENT_HEIGHT);
        image_constraints.pad_for_block_size = Some(BLOCK_SIZE);
        let with_blocks_bytes = padded_size_from_block_size(
            &image_constraints,
            without_blocks_bytes,
            &mut complain_to_stderr,
        )
        .unwrap();

        let mut blocks_image_format = image_format;
        let size = blocks_image_format.size.as_mut().unwrap();
        size.width = check_round_up_u32(size.width, BLOCK_SIZE.width).unwrap();
        size.height = check_round_up_u32(size.height, BLOCK_SIZE.height).unwrap();
        let with_blocks_bytes_gt_this = image_format::image_size(&blocks_image_format).unwrap();
        assert!(with_blocks_bytes > with_blocks_bytes_gt_this);

        // Because `SIZE_ALIGNMENT_HEIGHT == 2`, the shortest allowed height is 2 (halving max width
        // relative to height 1), so the `* 6 / 10` factor is slightly above `1/2` to provide a
        // simple upper bound without reimplementing the function under test.
        let max_width_if_height_were_1 = check_round_down_u64(
            without_blocks_bytes / BYTES_PER_PIXEL,
            u64::from(BYTES_PER_ROW_DIVISOR) / BYTES_PER_PIXEL,
        )
        .unwrap();
        let padding_lt_this = max_width_if_height_were_1
            * u64::from(BLOCK_SIZE.height - SIZE_ALIGNMENT_HEIGHT)
            * BYTES_PER_PIXEL
            * 6
            / 10;
        assert!(with_blocks_bytes < without_blocks_bytes + padding_lt_this);

        // Exact overhead ratio is 2.0 (< 4.0 without height alignment), illustrating why setting
        // `max_size.width` is still important when using `pad_for_block_size`.
        let ratio = (with_blocks_bytes as f64) / (without_blocks_bytes as f64);
        assert!(ratio <= 2.001, "block_padded_over_not_padded: {ratio}");
    }

    #[fuchsia::test]
    fn max_size_width_set_limits_vmo_bytes_overhead() {
        const WIDTH: u32 = 450;
        const WIDTH_MULTIPLE: u32 = 4;
        const HEIGHT: u32 = 450;
        const BYTES_PER_PIXEL: u64 = 4;
        const BYTES_PER_ROW_DIVISOR: u32 = 64;

        let mut image_constraints = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
            min_size: Some(fmath::SizeU { width: 1, height: 1 }),
            required_max_size_list: Some(vec![fmath::SizeU { width: WIDTH, height: HEIGHT }]),
            max_size: Some(fmath::SizeU { width: WIDTH_MULTIPLE * WIDTH, height: 0xFFFF_FFFF }),
            bytes_per_row_divisor: Some(BYTES_PER_ROW_DIVISOR),
            size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            max_bytes_per_row: Some(0xFFFF_FFFF),
            ..Default::default()
        };

        let image_format =
            image_format::constraints_to_image_format(&image_constraints, WIDTH, HEIGHT).unwrap();
        let without_blocks_bytes = image_format::image_size(&image_format).unwrap();
        let expected_without_blocks_bytes = check_round_up_u64(
            BYTES_PER_PIXEL * u64::from(WIDTH),
            u64::from(BYTES_PER_ROW_DIVISOR),
        )
        .unwrap()
            * u64::from(HEIGHT);
        assert_eq!(expected_without_blocks_bytes, without_blocks_bytes);

        const BLOCK_SIZE: fmath::SizeU = fmath::SizeU { width: 4, height: 4 };
        image_constraints.pad_for_block_size = Some(BLOCK_SIZE);
        let with_blocks_bytes = padded_size_from_block_size(
            &image_constraints,
            without_blocks_bytes,
            &mut complain_to_stderr,
        )
        .unwrap();

        let mut blocks_image_format = image_format;
        let size = blocks_image_format.size.as_mut().unwrap();
        size.width = check_round_up_u32(size.width, BLOCK_SIZE.width).unwrap();
        size.height = check_round_up_u32(size.height, BLOCK_SIZE.height).unwrap();
        let with_blocks_bytes_gt_this = image_format::image_size(&blocks_image_format).unwrap();
        assert!(with_blocks_bytes > with_blocks_bytes_gt_this);

        // With `max_size.width` capped, the worst-case padding is a 1-pixel-tall image of width
        // `max_size.width`, which adds `BLOCK_SIZE.height - 1` padded rows.
        let max_padding = check_round_up_u64(
            u64::from(WIDTH_MULTIPLE * WIDTH) * BYTES_PER_PIXEL,
            u64::from(BYTES_PER_ROW_DIVISOR),
        )
        .unwrap()
            * u64::from(BLOCK_SIZE.height - 1);
        assert_eq!(without_blocks_bytes + max_padding, with_blocks_bytes);

        // Anti-regression guard (observed ~1.0259).
        let ratio = (with_blocks_bytes as f64) / (without_blocks_bytes as f64);
        assert!(ratio <= 1.026, "block_padded_over_not_padded: {ratio}");
    }

    #[fuchsia::test]
    fn size_alignment_equal_to_block_size_gives_zero_overhead() {
        const BLOCK_SIZE: fmath::SizeU = fmath::SizeU { width: 4, height: 4 };
        const WIDTH: u32 = 452; // round_up(450, 4)
        const HEIGHT: u32 = 452;
        const BYTES_PER_PIXEL: u64 = 4;
        const BYTES_PER_ROW_DIVISOR: u32 = 64;

        let mut image_constraints = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
            min_size: Some(fmath::SizeU { width: 1, height: 1 }),
            required_max_size_list: Some(vec![fmath::SizeU { width: WIDTH, height: HEIGHT }]),
            max_size: Some(fmath::SizeU { width: 0xFFFF_FFFE, height: 0xFFFF_FFFF }),
            bytes_per_row_divisor: Some(BYTES_PER_ROW_DIVISOR),
            size_alignment: Some(BLOCK_SIZE),
            max_bytes_per_row: Some(0xFFFF_FFFF),
            ..Default::default()
        };

        let image_format =
            image_format::constraints_to_image_format(&image_constraints, WIDTH, HEIGHT).unwrap();
        let without_blocks_bytes = image_format::image_size(&image_format).unwrap();
        let expected_without_blocks_bytes = check_round_up_u64(
            BYTES_PER_PIXEL * u64::from(WIDTH),
            u64::from(BYTES_PER_ROW_DIVISOR),
        )
        .unwrap()
            * u64::from(HEIGHT);
        assert_eq!(expected_without_blocks_bytes, without_blocks_bytes);

        image_constraints.pad_for_block_size = Some(BLOCK_SIZE);
        let with_blocks_bytes = padded_size_from_block_size(
            &image_constraints,
            without_blocks_bytes,
            &mut complain_to_stderr,
        )
        .unwrap();

        // Because `size_alignment == BLOCK_SIZE`, every allowed image already consists of complete
        // blocks and requires zero padding.
        assert_eq!(without_blocks_bytes, with_blocks_bytes);
    }

    #[fuchsia::test]
    fn mini_stress() {
        // Bounded duration so sanitizer / slow-hardware builds finish well within test timeouts
        // while still running at least `MIN_PROBES` probes.
        const MAX_DURATION: Duration = Duration::from_millis(3000);
        const MIN_PROBES: u64 = 100_000;
        const MAX_PROBES: u64 = 10_000_000;
        const INNER_TRIES_PER_OUTER_TRY: u64 = 80;

        const MIN_BLOCK_SIZE_DIM_LOG2: u32 = 1;
        const MAX_BLOCK_SIZE_DIM_LOG2: u32 = 12;
        const MIN_DIMENSION: u32 = 1;
        // Keeping dimensions bounded increases the probability of hitting tight boundary cases.
        const MAX_DIMENSION: u32 = 16384;
        const MIN_SIZE_ALIGNMENT_DIM_LOG2: u32 = 0;
        const MAX_SIZE_ALIGNMENT_DIM_LOG2: u32 = 12;
        const MIN_BYTES_PER_ROW_DIVISOR: u32 = 1;
        // Intentionally includes non-power-of-2 factors (1..=23) to stress general divisibility.
        const MAX_BYTES_PER_ROW_DIVISOR_FACTOR: u32 = 23;
        const MAX_SIZE_NOT_CAPPED: fmath::SizeU =
            fmath::SizeU { width: 0x7FFF_FFFF, height: 0xFFFF_FFFF };

        let seed: u64 = 0x5EED_0001;
        let mut prng = StdRng::seed_from_u64(seed);

        // `NON_TILED_SINGLE_PLANE_FORMATS` are all tested with `Linear` modifier.
        let linear = fimages2::PixelFormatModifier::Linear;
        for &pf in NON_TILED_SINGLE_PLANE_FORMATS {
            assert!(image_format::is_non_tiled_single_plane(&fsysmem2::PixelFormatAndModifier {
                pixel_format: pf,
                pixel_format_modifier: linear,
            }));
        }

        let mut probe_success_count: u64 = 0;
        let mut probe_count: u64 = 0;
        let begin_time = Instant::now();

        while probe_success_count == 0
            || probe_count < MIN_PROBES
            || (probe_count < MAX_PROBES && begin_time.elapsed() < MAX_DURATION)
        {
            let block_width =
                1u32 << prng.random_range(MIN_BLOCK_SIZE_DIM_LOG2..=MAX_BLOCK_SIZE_DIM_LOG2);
            let block_height =
                1u32 << prng.random_range(MIN_BLOCK_SIZE_DIM_LOG2..=MAX_BLOCK_SIZE_DIM_LOG2);
            let block_size = fmath::SizeU { width: block_width, height: block_height };
            let pixel_format = NON_TILED_SINGLE_PLANE_FORMATS
                [prng.random_range(0..NON_TILED_SINGLE_PLANE_FORMATS.len())];
            let stride_bytes_per_width_pixel =
                image_format::stride_bytes_per_width_pixel(&fsysmem2::PixelFormatAndModifier {
                    pixel_format,
                    pixel_format_modifier: linear,
                })
                .unwrap();
            let bytes_per_row_divisor = checked_lcm_u32(
                prng.random_range(MIN_BYTES_PER_ROW_DIVISOR..=MAX_BYTES_PER_ROW_DIVISOR_FACTOR),
                stride_bytes_per_width_pixel * block_size.width,
            )
            .unwrap();
            let size_alignment_width = 1u32
                << prng.random_range(MIN_SIZE_ALIGNMENT_DIM_LOG2..=MAX_SIZE_ALIGNMENT_DIM_LOG2);
            let size_alignment_height = 1u32
                << prng.random_range(MIN_SIZE_ALIGNMENT_DIM_LOG2..=MAX_SIZE_ALIGNMENT_DIM_LOG2);
            let allocate_width = check_round_up_u32(
                prng.random_range(MIN_DIMENSION..=MAX_DIMENSION),
                size_alignment_width,
            )
            .unwrap();
            let allocate_height = check_round_up_u32(
                prng.random_range(MIN_DIMENSION..=MAX_DIMENSION),
                size_alignment_height,
            )
            .unwrap();
            let min_size_width = prng.random_range(MIN_DIMENSION..=allocate_width);
            let min_size_height = prng.random_range(MIN_DIMENSION..=allocate_height);
            let is_max_size_capped: bool = prng.random();
            let max_size_width = if is_max_size_capped {
                prng.random_range(allocate_width..=MAX_DIMENSION)
            } else {
                MAX_SIZE_NOT_CAPPED.width
            };
            let max_size_height = if is_max_size_capped {
                prng.random_range(allocate_height..=MAX_DIMENSION)
            } else {
                MAX_SIZE_NOT_CAPPED.height
            };
            let is_bytes_per_row_capped: bool = prng.random();
            let min_bytes_per_row = check_round_up_u32(
                allocate_width * stride_bytes_per_width_pixel,
                bytes_per_row_divisor,
            )
            .unwrap();
            let max_bytes_per_row = if is_bytes_per_row_capped {
                prng.random_range(
                    min_bytes_per_row
                        ..=(min_bytes_per_row + MAX_DIMENSION * stride_bytes_per_width_pixel),
                )
            } else {
                0xFFFF_FFFF
            };

            let image_constraints = fsysmem2::ImageFormatConstraints {
                pixel_format: Some(pixel_format),
                pixel_format_modifier: Some(linear),
                min_size: Some(fmath::SizeU { width: min_size_width, height: min_size_height }),
                required_max_size_list: Some(vec![fmath::SizeU {
                    width: allocate_width,
                    height: allocate_height,
                }]),
                pad_for_block_size: Some(block_size),
                max_size: Some(fmath::SizeU { width: max_size_width, height: max_size_height }),
                bytes_per_row_divisor: Some(bytes_per_row_divisor),
                size_alignment: Some(fmath::SizeU {
                    width: size_alignment_width,
                    height: size_alignment_height,
                }),
                max_bytes_per_row: Some(max_bytes_per_row),
                ..Default::default()
            };

            let image_format = image_format::constraints_to_image_format(
                &image_constraints,
                allocate_width,
                allocate_height,
            )
            .unwrap_or_else(|e| panic!("seed={seed} allocate format failed: {e:?}"));
            let without_blocks_bytes = image_format::image_size(&image_format).unwrap();
            let expected_without_blocks_bytes = check_round_up_u64(
                u64::from(stride_bytes_per_width_pixel) * u64::from(allocate_width),
                u64::from(bytes_per_row_divisor),
            )
            .unwrap()
                * u64::from(allocate_height);
            assert_eq!(expected_without_blocks_bytes, without_blocks_bytes, "seed={seed}");

            let buffer_settings_size_bytes = without_blocks_bytes;
            let with_blocks_bytes = padded_size_from_block_size(
                &image_constraints,
                buffer_settings_size_bytes,
                &mut mute_complain,
            )
            .unwrap_or_else(|_| panic!("seed={seed} padded_size_from_block_size failed"));

            let mut constraints_for_block_aligned = image_constraints.clone();
            constraints_for_block_aligned.max_size = None;
            constraints_for_block_aligned.max_bytes_per_row = None;
            constraints_for_block_aligned.max_width_times_height = None;
            constraints_for_block_aligned.size_alignment = None;

            let min_probe_width =
                u64::from(check_round_up_u32(min_size_width, size_alignment_width).unwrap());
            let mut max_probe_width = (buffer_settings_size_bytes
                / u64::from(stride_bytes_per_width_pixel))
                + 2 * u64::from(block_width);
            max_probe_width = max_probe_width.min(u64::from(max_size_width));
            max_probe_width = max_probe_width.min(
                check_round_down_u64(
                    u64::from(max_bytes_per_row),
                    u64::from(bytes_per_row_divisor),
                )
                .unwrap()
                    / u64::from(stride_bytes_per_width_pixel),
            );
            // Without this limit, probes would hit `u32` overflows that the server safely rejects.
            let safety_limit = (0xFFFF_FFFFu64 - u64::from(bytes_per_row_divisor))
                / u64::from(stride_bytes_per_width_pixel);
            max_probe_width = max_probe_width.min(safety_limit);
            max_probe_width =
                check_round_down_u64(max_probe_width, u64::from(size_alignment_width)).unwrap();

            let min_probe_height =
                u64::from(check_round_up_u32(min_size_height, size_alignment_height).unwrap());
            // Use `bytes_per_row_divisor` as a row-bytes floor to narrow probe heights near the
            // boundary where `image_size <= buffer_settings_size_bytes`.
            let mut max_probe_height = (buffer_settings_size_bytes
                / u64::from(bytes_per_row_divisor))
                + 2 * u64::from(block_height);
            max_probe_height = max_probe_height.min(u64::from(max_size_height));
            max_probe_height =
                check_round_down_u64(max_probe_height, u64::from(size_alignment_height)).unwrap();

            for _ in 0..INNER_TRIES_PER_OUTER_TRY {
                probe_count += 1;

                let probe_width = check_round_up_u32(
                    prng.random_range((min_probe_width as u32)..=(max_probe_width as u32)),
                    size_alignment_width,
                )
                .unwrap();
                let probe_height = check_round_up_u32(
                    prng.random_range((min_probe_height as u32)..=(max_probe_height as u32)),
                    size_alignment_height,
                )
                .unwrap();

                debug_assert!(probe_width >= image_constraints.min_size.unwrap().width);
                debug_assert!(probe_height >= image_constraints.min_size.unwrap().height);
                debug_assert!(probe_width <= image_constraints.max_size.unwrap().width);
                debug_assert!(probe_height <= image_constraints.max_size.unwrap().height);
                debug_assert_eq!(probe_width % size_alignment_width, 0);
                debug_assert_eq!(probe_height % size_alignment_height, 0);

                let non_aligned_format = image_format::constraints_to_image_format(
                    &image_constraints,
                    probe_width,
                    probe_height,
                )
                .unwrap_or_else(|e| panic!("seed={seed} non-aligned probe failed: {e:?}"));
                let non_aligned_size_bytes = image_format::image_size(&non_aligned_format).unwrap();
                // Over half of random (width, height) pairs intentionally exceed
                // `buffer_settings_size_bytes` and are skipped so valid probes cluster near the
                // upper boundary.
                if non_aligned_size_bytes > buffer_settings_size_bytes {
                    continue;
                }

                let block_aligned_probe_width =
                    check_round_up_u32(probe_width, block_width).unwrap();
                let block_aligned_probe_height =
                    check_round_up_u32(probe_height, block_height).unwrap();
                let aligned_format = image_format::constraints_to_image_format(
                    &constraints_for_block_aligned,
                    block_aligned_probe_width,
                    block_aligned_probe_height,
                )
                .unwrap_or_else(|e| panic!("seed={seed} aligned probe failed: {e:?}"));
                let aligned_size_bytes = image_format::image_size(&aligned_format).unwrap();
                assert!(
                    aligned_size_bytes <= with_blocks_bytes,
                    "seed={seed}: aligned_size_bytes ({aligned_size_bytes:#x}) > with_blocks_bytes ({with_blocks_bytes:#x})"
                );
                probe_success_count += 1;
            }
        }
        assert!(probe_success_count > 0);
    }

    // Denser small-dimension stress test that verifies both upper-bound soundness (via random
    // probes) and exact tightness against the two candidate heights. Because the tightness check
    // mirrors the production candidate-height math, the independent random probes (and keeping
    // `mini_stress` alongside `mini_stress_2`) remain essential to catch shared-math bugs.
    #[fuchsia::test]
    fn mini_stress_2() {
        const MAX_DURATION: Duration = Duration::from_millis(3000);
        const MIN_PROBES: u64 = 100_000;
        const MAX_PROBES: u64 = 10_000_000;
        const INNER_TRIES_PER_OUTER_TRY: u64 = 40;

        const MIN_BLOCK_SIZE_DIM_LOG2: u32 = 1;
        const MAX_BLOCK_SIZE_DIM_LOG2: u32 = 6;
        const MIN_DIMENSION: u32 = 1;
        const MAX_DIMENSION: u32 = 256;
        const MIN_SIZE_ALIGNMENT_DIM_LOG2: u32 = 0;
        const MAX_SIZE_ALIGNMENT_DIM_LOG2: u32 = 6;
        const MIN_BYTES_PER_ROW_DIVISOR: u32 = 1;
        const MAX_BYTES_PER_ROW_DIVISOR_FACTOR: u32 = 8;
        const MAX_SIZE_NOT_CAPPED: fmath::SizeU =
            fmath::SizeU { width: 0x7FFF_FFFF, height: 0xFFFF_FFFF };

        let seed: u64 = 0x5EED_0001;
        let mut prng = StdRng::seed_from_u64(seed);
        let linear = fimages2::PixelFormatModifier::Linear;

        let mut probe_success_count: u64 = 0;
        let mut probe_count: u64 = 0;
        let begin_time = Instant::now();

        while probe_success_count == 0
            || probe_count < MIN_PROBES
            || (probe_count < MAX_PROBES && begin_time.elapsed() < MAX_DURATION)
        {
            let block_width =
                1u32 << prng.random_range(MIN_BLOCK_SIZE_DIM_LOG2..=MAX_BLOCK_SIZE_DIM_LOG2);
            let block_height =
                1u32 << prng.random_range(MIN_BLOCK_SIZE_DIM_LOG2..=MAX_BLOCK_SIZE_DIM_LOG2);
            let block_size = fmath::SizeU { width: block_width, height: block_height };
            let pixel_format = NON_TILED_SINGLE_PLANE_FORMATS
                [prng.random_range(0..NON_TILED_SINGLE_PLANE_FORMATS.len())];
            let stride_bytes_per_width_pixel =
                image_format::stride_bytes_per_width_pixel(&fsysmem2::PixelFormatAndModifier {
                    pixel_format,
                    pixel_format_modifier: linear,
                })
                .unwrap();
            let bytes_per_row_divisor = checked_lcm_u32(
                prng.random_range(MIN_BYTES_PER_ROW_DIVISOR..=MAX_BYTES_PER_ROW_DIVISOR_FACTOR),
                stride_bytes_per_width_pixel * block_size.width,
            )
            .unwrap();
            let size_alignment_width = 1u32
                << prng.random_range(MIN_SIZE_ALIGNMENT_DIM_LOG2..=MAX_SIZE_ALIGNMENT_DIM_LOG2);
            let size_alignment_height = 1u32
                << prng.random_range(MIN_SIZE_ALIGNMENT_DIM_LOG2..=MAX_SIZE_ALIGNMENT_DIM_LOG2);
            let allocate_width = check_round_up_u32(
                prng.random_range(MIN_DIMENSION..=MAX_DIMENSION),
                size_alignment_width,
            )
            .unwrap();
            let allocate_height = check_round_up_u32(
                prng.random_range(MIN_DIMENSION..=MAX_DIMENSION),
                size_alignment_height,
            )
            .unwrap();
            let min_size_width = prng.random_range(MIN_DIMENSION..=allocate_width);
            let min_size_height = prng.random_range(MIN_DIMENSION..=allocate_height);
            let is_max_size_capped: bool = prng.random();
            let max_size_width = if is_max_size_capped {
                prng.random_range(allocate_width..=MAX_DIMENSION)
            } else {
                MAX_SIZE_NOT_CAPPED.width
            };
            let max_size_height = if is_max_size_capped {
                prng.random_range(allocate_height..=MAX_DIMENSION)
            } else {
                MAX_SIZE_NOT_CAPPED.height
            };
            let is_bytes_per_row_capped: bool = prng.random();
            let min_bytes_per_row = check_round_up_u32(
                allocate_width * stride_bytes_per_width_pixel,
                bytes_per_row_divisor,
            )
            .unwrap();
            let max_bytes_per_row = if is_bytes_per_row_capped {
                prng.random_range(
                    min_bytes_per_row
                        ..=(min_bytes_per_row + MAX_DIMENSION * stride_bytes_per_width_pixel),
                )
            } else {
                0xFFFF_FFFF
            };

            let image_constraints = fsysmem2::ImageFormatConstraints {
                pixel_format: Some(pixel_format),
                pixel_format_modifier: Some(linear),
                min_size: Some(fmath::SizeU { width: min_size_width, height: min_size_height }),
                required_max_size_list: Some(vec![fmath::SizeU {
                    width: allocate_width,
                    height: allocate_height,
                }]),
                pad_for_block_size: Some(block_size),
                max_size: Some(fmath::SizeU { width: max_size_width, height: max_size_height }),
                bytes_per_row_divisor: Some(bytes_per_row_divisor),
                size_alignment: Some(fmath::SizeU {
                    width: size_alignment_width,
                    height: size_alignment_height,
                }),
                max_bytes_per_row: Some(max_bytes_per_row),
                ..Default::default()
            };

            let Ok(image_format) = image_format::constraints_to_image_format(
                &image_constraints,
                allocate_width,
                allocate_height,
            ) else {
                continue;
            };
            let buffer_settings_size_bytes = image_format::image_size(&image_format).unwrap();
            let with_blocks_bytes = padded_size_from_block_size(
                &image_constraints,
                buffer_settings_size_bytes,
                &mut mute_complain,
            )
            .unwrap_or_else(|_| panic!("seed={seed} padded_size_from_block_size failed"));

            let mut constraints_for_block_aligned = image_constraints.clone();
            constraints_for_block_aligned.max_size = None;
            constraints_for_block_aligned.max_bytes_per_row = None;
            constraints_for_block_aligned.max_width_times_height = None;
            constraints_for_block_aligned.size_alignment = None;

            // Verify tightness against the two candidate heights.
            let get_actual_padding = |height: u32| -> u64 {
                let max_row_size = check_round_down_u64(
                    buffer_settings_size_bytes / u64::from(height),
                    u64::from(bytes_per_row_divisor),
                )
                .unwrap();
                let mut max_width = max_row_size / u64::from(stride_bytes_per_width_pixel);
                max_width = max_width.min(u64::from(max_size_width));
                max_width = max_width.min(
                    check_round_down_u64(
                        u64::from(max_bytes_per_row),
                        u64::from(bytes_per_row_divisor),
                    )
                    .unwrap()
                        / u64::from(stride_bytes_per_width_pixel),
                );
                max_width =
                    check_round_down_u64(max_width, u64::from(size_alignment_width)).unwrap();
                if max_width < u64::from(min_size_width) {
                    return 0;
                }
                let Ok(non_aligned) = image_format::constraints_to_image_format(
                    &image_constraints,
                    max_width as u32,
                    height,
                ) else {
                    return 0;
                };
                let non_aligned_size = image_format::image_size(&non_aligned).unwrap();
                let aligned_w =
                    check_round_up_u64(max_width, u64::from(block_width)).unwrap() as u32;
                let aligned_h =
                    check_round_up_u64(u64::from(height), u64::from(block_height)).unwrap() as u32;
                let Ok(aligned) = image_format::constraints_to_image_format(
                    &constraints_for_block_aligned,
                    aligned_w,
                    aligned_h,
                ) else {
                    return 0;
                };
                let aligned_size = image_format::image_size(&aligned).unwrap();
                aligned_size - non_aligned_size
            };

            let h1 = check_round_up_u32(min_size_height, size_alignment_height).unwrap();
            let padding1 = get_actual_padding(h1);
            let h2 = check_round_up_u64(
                check_round_down_u64(u64::from(h1) - 1, u64::from(block_height)).unwrap()
                    + u64::from(block_height)
                    + 1,
                u64::from(size_alignment_height),
            )
            .unwrap() as u32;
            let padding2 = if h2 <= max_size_height { get_actual_padding(h2) } else { 0 };
            let expected_with_blocks_bytes = buffer_settings_size_bytes + padding1.max(padding2);
            assert_eq!(expected_with_blocks_bytes, with_blocks_bytes, "seed={seed} not tight");

            let min_probe_width =
                u64::from(check_round_up_u32(min_size_width, size_alignment_width).unwrap());
            let mut max_probe_width = (buffer_settings_size_bytes
                / u64::from(stride_bytes_per_width_pixel))
                + 2 * u64::from(block_width);
            max_probe_width = max_probe_width.min(u64::from(max_size_width));
            max_probe_width = max_probe_width.min(
                check_round_down_u64(
                    u64::from(max_bytes_per_row),
                    u64::from(bytes_per_row_divisor),
                )
                .unwrap()
                    / u64::from(stride_bytes_per_width_pixel),
            );
            let safety_limit = (0xFFFF_FFFFu64 - u64::from(bytes_per_row_divisor))
                / u64::from(stride_bytes_per_width_pixel);
            max_probe_width = max_probe_width.min(safety_limit);
            max_probe_width =
                check_round_down_u64(max_probe_width, u64::from(size_alignment_width)).unwrap();

            let min_probe_height =
                u64::from(check_round_up_u32(min_size_height, size_alignment_height).unwrap());
            let mut max_probe_height = (buffer_settings_size_bytes
                / u64::from(bytes_per_row_divisor))
                + 2 * u64::from(block_height);
            max_probe_height = max_probe_height.min(u64::from(max_size_height));
            max_probe_height =
                check_round_down_u64(max_probe_height, u64::from(size_alignment_height)).unwrap();

            for _ in 0..INNER_TRIES_PER_OUTER_TRY {
                probe_count += 1;
                let probe_width = check_round_up_u32(
                    prng.random_range((min_probe_width as u32)..=(max_probe_width as u32)),
                    size_alignment_width,
                )
                .unwrap();
                let probe_height = check_round_up_u32(
                    prng.random_range((min_probe_height as u32)..=(max_probe_height as u32)),
                    size_alignment_height,
                )
                .unwrap();

                let non_aligned_format = image_format::constraints_to_image_format(
                    &image_constraints,
                    probe_width,
                    probe_height,
                )
                .unwrap_or_else(|e| panic!("seed={seed} non-aligned probe failed: {e:?}"));
                let non_aligned_size_bytes = image_format::image_size(&non_aligned_format).unwrap();
                if non_aligned_size_bytes > buffer_settings_size_bytes {
                    continue;
                }

                let block_aligned_probe_width =
                    check_round_up_u32(probe_width, block_width).unwrap();
                let block_aligned_probe_height =
                    check_round_up_u32(probe_height, block_height).unwrap();
                let aligned_format = image_format::constraints_to_image_format(
                    &constraints_for_block_aligned,
                    block_aligned_probe_width,
                    block_aligned_probe_height,
                )
                .unwrap_or_else(|e| panic!("seed={seed} aligned probe failed: {e:?}"));
                let aligned_size_bytes = image_format::image_size(&aligned_format).unwrap();
                assert!(
                    aligned_size_bytes <= with_blocks_bytes,
                    "seed={seed}: aligned_size_bytes ({aligned_size_bytes:#x}) > with_blocks_bytes ({with_blocks_bytes:#x})"
                );
                probe_success_count += 1;
            }
        }
        assert!(probe_success_count > 0);
    }

    #[fuchsia::test]
    fn check_round_up_large_aligned_no_overflow() {
        let image_constraints = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::A2B10G10R10),
            pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
            min_size: Some(fmath::SizeU { width: 3287, height: 1 }),
            max_size: Some(fmath::SizeU { width: 1073741823, height: 4294967295 }),
            bytes_per_row_divisor: Some(344064),
            size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            max_bytes_per_row: Some(0xFFFF_FFFF),
            pad_for_block_size: Some(fmath::SizeU { width: 4, height: 4 }),
            ..Default::default()
        };

        // Height = 1, width = 1073737728 gives row bytes 4294950912.
        let buffer_settings_size_bytes: u64 = 4294950912;
        assert!(
            padded_size_from_block_size(
                &image_constraints,
                buffer_settings_size_bytes,
                &mut complain_to_stderr,
            )
            .is_ok()
        );
    }

    #[fuchsia::test]
    fn block_height_one_allows_u32_max_width_with_zero_extra_padding() {
        let image_constraints = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
            min_size: Some(fmath::SizeU { width: 450, height: 450 }),
            max_size: Some(fmath::SizeU { width: u32::MAX, height: u32::MAX }),
            bytes_per_row_divisor: Some(64),
            size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            max_bytes_per_row: Some(u32::MAX),
            pad_for_block_size: Some(fmath::SizeU { width: 16, height: 1 }),
            ..Default::default()
        };
        let buffer_settings_size_bytes: u64 = 1856 * 450;
        let padded = padded_size_from_block_size(
            &image_constraints,
            buffer_settings_size_bytes,
            &mut complain_to_stderr,
        )
        .unwrap();
        assert_eq!(padded, buffer_settings_size_bytes);
    }
}
