// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Constraint sanitization, flattening, `DO_NOT_CARE` fanout, multi-participant accumulation,
//! heap/coherency-domain selection, pixel-format tie-breaking, and verbose constraint logging.

use std::collections::HashSet;

use bind_fuchsia_sysmem_heap as sysmem_heap;
use fidl_fuchsia_hardware_sysmem as fhw_sysmem;
use fidl_fuchsia_images2 as fimages2;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_sysmem2 as fsysmem2;

use crate::logging::IndentTracker;
use crate::memory_allocator::MemoryAllocator;
use crate::node_properties::NodeId;
use crate::utils::{
    check_round_down_u32, check_round_up_u32, checked_lcm_u32, is_any_usage, is_cpu_usage,
    is_none_usage_permit_allocation,
};

/// Sanitization stage controlling which default-filling and cross-participant checks apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckSanitizeStage {
    /// Initial empty accumulation target before any participant is accumulated.
    Initial,
    /// Single participant's constraints prior to accumulation into the aggregate.
    NotAggregated,
    /// Final aggregated constraints across all active participants.
    Aggregated,
}

/// One participant's cloned constraints entry fed into [`combine_constraints`].
pub struct ConstraintsEntry {
    pub constraints: fsysmem2::BufferCollectionConstraints,
    pub must_match_settings: Option<fsysmem2::SingleBufferSettings>,
    pub node_id: Option<NodeId>,
}

/// Narrow context provided by `LogicalBufferCollection` (or unit tests) to the constraint engine.
pub trait ConstraintsContext {
    fn is_secure_mem_ready(&self) -> bool;
    fn foreach_secure_heap(&self, f: &mut dyn FnMut(&fsysmem2::Heap) -> bool);
    fn get_heap_coherency_domain_support(
        &self,
        heap: &fsysmem2::Heap,
    ) -> Option<fhw_sysmem::CoherencyDomainSupport>;
    fn is_verbose_logging(&self) -> bool;
    fn should_log_info(&self) -> bool;
    fn set_current_node(&mut self, node_id: Option<NodeId>);
    fn log_info(&self, msg: &str);
    fn log_warn(&self, msg: &str);
    fn log_error(&self, msg: &str);
    fn log_client_info(&self, node_id: Option<NodeId>, msg: &str);
}

/// Maps all supported color spaces to a preference rank (lower = more desirable).
fn color_space_ranking(cs: fimages2::ColorSpace) -> u32 {
    match cs {
        fimages2::ColorSpace::Srgb => 1,
        fimages2::ColorSpace::Rec2100 => 2,
        fimages2::ColorSpace::Rec2020 => 3,
        fimages2::ColorSpace::Rec709 => 4,
        fimages2::ColorSpace::Rec601PalFullRange => 5,
        fimages2::ColorSpace::Rec601Pal => 6,
        fimages2::ColorSpace::Rec601NtscFullRange => 7,
        fimages2::ColorSpace::Rec601Ntsc => 8,
        fimages2::ColorSpace::Passthrough => 9,
        _ => u32::MAX,
    }
}

/// Constructs a `PixelFormatAndModifier` from a sanitized `ImageFormatConstraints`.
pub(crate) fn sanitized_pixel_format_and_modifier(
    ifc: &fsysmem2::ImageFormatConstraints,
) -> fsysmem2::PixelFormatAndModifier {
    fsysmem2::PixelFormatAndModifier {
        pixel_format: ifc.pixel_format.unwrap_or(fimages2::PixelFormat::Invalid),
        pixel_format_modifier: ifc
            .pixel_format_modifier
            .unwrap_or(fimages2::PixelFormatModifier::Invalid),
    }
}

/// Validates a color space array and returns `Ok(true)` iff it consists solely of
/// `[ColorSpace::DoNotCare]`, `Ok(false)` iff it contains non-empty specific color spaces, or
/// `Err(zx::Status::INVALID_ARGS)` if empty or mixes `DoNotCare` with other color spaces.
fn is_color_space_array_do_not_care(
    color_spaces: &[fimages2::ColorSpace],
) -> Result<bool, zx::Status> {
    if color_spaces.is_empty() {
        return Err(zx::Status::INVALID_ARGS);
    }
    let do_not_care_count =
        color_spaces.iter().filter(|&&cs| cs == fimages2::ColorSpace::DoNotCare).count();
    if do_not_care_count >= 1 && color_spaces.len() != 1 {
        return Err(zx::Status::INVALID_ARGS);
    }
    debug_assert!(do_not_care_count <= 1);
    Ok(do_not_care_count != 0)
}

/// Returns `true` iff either `pixel_format` or `pixel_format_modifier` is `DoNotCare`.
fn is_pixel_format_and_modifier_at_least_partly_do_not_care(
    a: &fsysmem2::PixelFormatAndModifier,
) -> bool {
    a.pixel_format == fimages2::PixelFormat::DoNotCare
        || a.pixel_format_modifier == fimages2::PixelFormatModifier::DoNotCare
}

/// Combines two compatible `PixelFormatAndModifier`s, replacing `DoNotCare` fields from `a` with
/// the corresponding fields from `b`.
fn combine_pixel_format_and_modifier(
    a: &fsysmem2::PixelFormatAndModifier,
    b: &fsysmem2::PixelFormatAndModifier,
) -> fsysmem2::PixelFormatAndModifier {
    let mut result = a.clone();
    if result.pixel_format == fimages2::PixelFormat::DoNotCare {
        result.pixel_format = b.pixel_format;
    }
    if result.pixel_format_modifier == fimages2::PixelFormatModifier::DoNotCare {
        result.pixel_format_modifier = b.pixel_format_modifier;
    }
    result
}

/// Returns `true` iff `a` and `b` are combineable (equal or `DoNotCare` in each component) and,
/// if combining resolves both fields to specific values, the resulting format is supported by
/// `image_format`.
fn is_pixel_format_and_modifier_combineable(
    a: &fsysmem2::PixelFormatAndModifier,
    b: &fsysmem2::PixelFormatAndModifier,
) -> bool {
    let pf_ok = a.pixel_format == b.pixel_format
        || a.pixel_format == fimages2::PixelFormat::DoNotCare
        || b.pixel_format == fimages2::PixelFormat::DoNotCare;
    let mod_ok = a.pixel_format_modifier == b.pixel_format_modifier
        || a.pixel_format_modifier == fimages2::PixelFormatModifier::DoNotCare
        || b.pixel_format_modifier == fimages2::PixelFormatModifier::DoNotCare;
    if !pf_ok || !mod_ok {
        return false;
    }
    let provisional = combine_pixel_format_and_modifier(a, b);
    if !is_pixel_format_and_modifier_at_least_partly_do_not_care(&provisional)
        && !image_format::is_supported(&provisional)
    {
        // To be combineable, a resulting specific (non-`DoNotCare`) format must be supported.
        //
        // This is in contrast to a client explicitly specifying an unsupported format, which
        // causes allocation failure rather than simply making the pair non-combineable.
        return false;
    }
    true
}

/// Fans out any `DoNotCare` pixel format / modifier entries in `to_update` against matching entries
/// in `to_match`, filtering out color spaces unsupported by the concrete fanout format.
fn replicate_any_pixel_format_and_modifier_do_not_cares(
    to_match: &[fsysmem2::ImageFormatConstraints],
    to_update: &mut Vec<fsysmem2::ImageFormatConstraints>,
) -> bool {
    // Reaching this many entries would require duplicate entries (rejected earlier) or invalid
    // values.
    const MAX_ITEM_COUNT: usize = 512;

    let mut to_append: Vec<fsysmem2::ImageFormatConstraints> = Vec::new();
    let mut ui = 0;
    while ui < to_update.len() {
        let u_pfm = sanitized_pixel_format_and_modifier(&to_update[ui]);
        if !is_pixel_format_and_modifier_at_least_partly_do_not_care(&u_pfm) {
            ui += 1;
            continue;
        }

        // If `to_match` also has `DoNotCare`, this moves `to_fan_out` to `to_append` and back to
        // `to_update`, which is benign. If `to_match` has no entries combineable with `to_fan_out`,
        // `to_fan_out` is dropped without replacement; that is fine, though the caller still must
        // perform its own filtering to remove non-`DoNotCare` items that can't combine.
        let to_fan_out = to_update.swap_remove(ui);

        for m_ifc in to_match {
            let m_pfm = sanitized_pixel_format_and_modifier(m_ifc);
            if !is_pixel_format_and_modifier_combineable(&m_pfm, &u_pfm) {
                continue;
            }
            let mut cloned_entry = to_fan_out.clone();
            let combined_pfm = combine_pixel_format_and_modifier(&u_pfm, &m_pfm);
            cloned_entry.pixel_format = Some(combined_pfm.pixel_format);
            cloned_entry.pixel_format_modifier = Some(combined_pfm.pixel_format_modifier);

            // Filter out color spaces unsupported with the fanout format so fanout doesn't cause
            // later allocation failure.
            let is_cs_dnc =
                is_color_space_array_do_not_care(cloned_entry.color_spaces.as_deref().unwrap())
                    .expect("color_spaces already validated");
            if !is_pixel_format_and_modifier_at_least_partly_do_not_care(&combined_pfm)
                && !is_cs_dnc
            {
                let color_spaces = cloned_entry.color_spaces.as_mut().unwrap();
                let mut ci = 0;
                while ci < color_spaces.len() {
                    if !image_format::is_supported_color_space_for_pixel_format(
                        color_spaces[ci],
                        &combined_pfm,
                    ) {
                        color_spaces.swap_remove(ci);
                        continue;
                    }
                    ci += 1;
                }
                if color_spaces.is_empty() {
                    // If a client is triggering this and doesn't actually care about specific
                    // color spaces, it should consider using `ColorSpace::DoNotCare` instead. If
                    // it genuinely cares about specific color spaces, relying on this filtering is
                    // fine.
                    log::info!(
                        "omitting DoNotCare fanout format because zero remaining color spaces \
                         supported with format: {} {:#x}",
                        combined_pfm.pixel_format.into_primitive(),
                        combined_pfm.pixel_format_modifier.into_primitive()
                    );
                    continue;
                }
            }

            if to_append.len() + to_update.len() >= MAX_ITEM_COUNT {
                log::error!("too many entries; caller sending invalid values?");
                return false;
            }
            to_append.push(cloned_entry);
        }
        // Intentionally do not increment `ui`; `swap_remove` placed a new item at `ui`.
    }

    to_update.extend(to_append);
    true
}

fn replicate_color_space_do_not_care(
    to_match: &[fimages2::ColorSpace],
    to_update: &mut Vec<fimages2::ColorSpace>,
) {
    debug_assert!(!is_color_space_array_do_not_care(to_match).unwrap());
    debug_assert!(is_color_space_array_do_not_care(to_update).unwrap());
    debug_assert_eq!(to_update.len(), 1);
    to_update.clear();
    to_update.extend_from_slice(to_match);
}

/// Returns `true` iff `constraints` requires secure memory.
pub fn is_secure_required(constraints: &fsysmem2::BufferCollectionConstraints) -> bool {
    constraints.buffer_memory_constraints.as_ref().and_then(|b| b.secure_required).unwrap_or(false)
}

/// Returns `true` iff `pixel_format` has an alpha or X channel (for deciding whether
/// `is_alpha_present` is retained on the allocation result).
pub fn has_alpha_or_x(pixel_format: fimages2::PixelFormat) -> bool {
    debug_assert_ne!(pixel_format, fimages2::PixelFormat::DoNotCare);
    debug_assert_ne!(pixel_format, fimages2::PixelFormat::Invalid);
    match pixel_format {
        fimages2::PixelFormat::R8G8B8A8
        | fimages2::PixelFormat::R8G8B8X8
        | fimages2::PixelFormat::B8G8R8A8
        | fimages2::PixelFormat::B8G8R8X8
        | fimages2::PixelFormat::R2G2B2X2
        | fimages2::PixelFormat::A2R10G10B10
        | fimages2::PixelFormat::A2B10G10R10 => true,
        fimages2::PixelFormat::I420
        | fimages2::PixelFormat::M420
        | fimages2::PixelFormat::Nv12
        | fimages2::PixelFormat::Yuy2
        | fimages2::PixelFormat::Mjpeg
        | fimages2::PixelFormat::Yv12
        | fimages2::PixelFormat::B8G8R8
        | fimages2::PixelFormat::R5G6B5
        | fimages2::PixelFormat::R3G3B2
        | fimages2::PixelFormat::L8
        | fimages2::PixelFormat::R8
        | fimages2::PixelFormat::R8G8
        | fimages2::PixelFormat::P010
        | fimages2::PixelFormat::R8G8B8
        | fimages2::PixelFormat::R16 => false,
        other => {
            log::error!("has_alpha_or_x missing case for value: {}", other.into_primitive());
            false
        }
    }
}

// TODO(https://fxbug.dev/587282662): Consider rejecting `secure_required` + any non-secure heaps, including the
// potentially-implicit `SYSTEM_RAM` heap.
//
// TODO(https://fxbug.dev/587282662): From a particular participant, CPU usage without a CPU-accessible heap
// permitted should fail.
//
// TODO(https://fxbug.dev/587282662): From a particular participant, be more picky about which domains are supported
// vs. which heaps are supported.
/// Returns `true` iff `heap` is permitted by `constraints.permitted_heaps` (empty list means any
/// heap is permitted).
fn is_permitted_heap(
    constraints: &fsysmem2::BufferMemoryConstraints,
    heap: &fsysmem2::Heap,
) -> bool {
    match constraints.permitted_heaps.as_deref() {
        Some(heaps) if !heaps.is_empty() => heaps.iter().any(|h| h == heap),
        _ => true,
    }
}

/// Returns `true` iff either `cpu_domain_supported` or `ram_domain_supported` is true.
fn is_cpu_access_supported(constraints: &fsysmem2::BufferMemoryConstraints) -> bool {
    constraints.cpu_domain_supported.unwrap_or(false)
        || constraints.ram_domain_supported.unwrap_or(false)
}

/// Returns `true` iff `heap` is one of the registered secure heaps.
fn is_secure_heap(ctx: &dyn ConstraintsContext, heap: &fsysmem2::Heap) -> bool {
    let mut found = false;
    ctx.foreach_secure_heap(&mut |secure_heap| {
        if heap == secure_heap {
            found = true;
            return false;
        }
        true
    });
    found
}

/// Returns `true` iff `constraints` permits at least one registered secure heap and supports the
/// `Inaccessible` coherency domain.
pub fn is_secure_permitted(
    ctx: &dyn ConstraintsContext,
    constraints: &fsysmem2::BufferMemoryConstraints,
) -> bool {
    // Without `is_secure_mem_ready()`, we don't know about all expected secure heaps yet, so we
    // can't determine whether `constraints` permits a secure heap that is missing currently but
    // will be registered shortly.
    debug_assert!(
        ctx.is_secure_mem_ready(),
        "is_secure_permitted called before is_secure_mem_ready"
    );
    if !constraints.inaccessible_domain_supported.unwrap_or(false) {
        return false;
    }
    let mut found = false;
    ctx.foreach_secure_heap(&mut |secure_heap| {
        if is_permitted_heap(constraints, secure_heap) {
            found = true;
            return false;
        }
        true
    });
    found
}

/// Returns `true` iff at least one participant specifies a non-zero buffer or image size bound.
fn is_min_buffer_size_specified_by_any_participant(entries: &[ConstraintsEntry]) -> bool {
    debug_assert!(!entries.is_empty());
    for entry in entries {
        let c = &entry.constraints;
        if c.buffer_memory_constraints
            .as_ref()
            .and_then(|bmc| bmc.min_size_bytes)
            .is_some_and(|v| v > 0)
        {
            return true;
        }
        if let Some(ifcs) = &c.image_format_constraints {
            for ifc in ifcs {
                if ifc.min_size.is_some_and(|s| s.width > 0 && s.height > 0) {
                    return true;
                }
                if ifc.required_max_size.is_some_and(|s| s.width > 0 && s.height > 0) {
                    return true;
                }
                if let Some(list) = &ifc.required_max_size_list {
                    if list.iter().any(|s| s.width > 0 && s.height > 0) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Synthesizes constraints matching an already-allocated collection's `SingleBufferSettings` (for
/// late logical allocation via `AttachToken()`, `SetConstraintsRequest.must_match_vmo`, and
/// `Allocator.GetVmoInfo` `constraints_to_check`).
///
/// The returned constraints permit buffer sizes from `size_bytes` up to `raw_vmo_size` (so that
/// collections allocated with `pad_for_block_size` / `pad_beyond_image_size_bytes` can be
/// re-derived), so on their own they do NOT pin the size. Callers MUST verify that the
/// `SingleBufferSettings` generated from the combined constraints exactly equal `settings`.
pub(crate) fn get_existing_constraints(
    ctx: &dyn ConstraintsContext,
    settings: &fsysmem2::SingleBufferSettings,
    min_buffer_count: Option<u32>,
    max_buffer_count: Option<u32>,
) -> fsysmem2::BufferCollectionConstraints {
    let bs = settings.buffer_settings.as_ref().expect("buffer_settings present");
    let size_bytes = bs.size_bytes.expect("size_bytes present");
    let is_phys_contig = bs.is_physically_contiguous.expect("is_physically_contiguous present");
    let is_secure = bs.is_secure.expect("is_secure present");
    let heap = bs.heap.as_ref().expect("heap present").clone();
    debug_assert_eq!(is_secure, is_secure_heap(ctx, &heap));

    // Explicitly specify all three `*_domain_supported` fields so
    // `check_sanitize_buffer_memory_constraints` won't fill in usage-based defaults.
    let (cpu_sup, ram_sup, inacc_sup) = match bs.coherency_domain.expect("coherency_domain present")
    {
        fsysmem2::CoherencyDomain::Cpu => (true, false, false),
        fsysmem2::CoherencyDomain::Ram => (false, true, false),
        fsysmem2::CoherencyDomain::Inaccessible => (false, false, true),
        other => panic!("unexpected CoherencyDomain: {other:?}"),
    };

    let bmc = fsysmem2::BufferMemoryConstraints {
        min_size_bytes: Some(size_bytes),
        // Allow up to `raw_vmo_size` so collections allocated with `pad_for_block_size`
        // (`height > 1`) or `pad_beyond_image_size_bytes` satisfy `size_plus_pad_* <= max_size_bytes`.
        // Callers enforcing `must_match_vmo` / late allocation / `GetVmoInfo` separately verify
        // exact `SingleBufferSettings` equality (including `size_bytes` and `raw_vmo_size`).
        max_size_bytes: Some(bs.raw_vmo_size.unwrap_or(size_bytes)),
        physically_contiguous_required: is_phys_contig.then_some(true),
        secure_required: is_secure.then_some(true),
        cpu_domain_supported: Some(cpu_sup),
        ram_domain_supported: Some(ram_sup),
        inaccessible_domain_supported: Some(inacc_sup),
        permitted_heaps: Some(vec![heap]),
        ..Default::default()
    };

    // Pin the chosen format so late logical allocation can neither loosen nor tighten constraints,
    // and selects the same `PixelFormat` that was already allocated.
    let image_format_constraints =
        settings.image_format_constraints.as_ref().map(|ifc| vec![ifc.clone()]);

    fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            none: Some(fsysmem2::NONE_USAGE),
            ..Default::default()
        }),
        min_buffer_count,
        max_buffer_count,
        buffer_memory_constraints: Some(bmc),
        image_format_constraints,
        ..Default::default()
    }
}

/// Appends synthetic constraint entries for any participant entry that specified `must_match_vmo`,
/// returning the extracted `must_match_settings` values.
///
/// Because [`get_existing_constraints`] relaxes `max_size_bytes` to `raw_vmo_size`, these
/// synthetic entries do not pin `size_bytes` on their own. Callers MUST verify that the
/// `SingleBufferSettings` generated after [`combine_constraints`] exactly equal every returned
/// `SingleBufferSettings`.
#[must_use]
pub(crate) fn augment_constraints_list(
    ctx: &dyn ConstraintsContext,
    constraints_list: &mut Vec<ConstraintsEntry>,
) -> Vec<fsysmem2::SingleBufferSettings> {
    let mut must_match_settings = Vec::new();
    let starting_size = constraints_list.len();
    for i in 0..starting_size {
        let Some(must_match) = constraints_list[i].must_match_settings.take() else {
            continue;
        };
        let synthetic = get_existing_constraints(ctx, &must_match, None, None);
        must_match_settings.push(must_match);
        constraints_list.push(ConstraintsEntry {
            constraints: synthetic,
            must_match_settings: None,
            node_id: None,
        });
    }
    must_match_settings
}

/// Combines all participant constraints into a single sanitized aggregated
/// [`fsysmem2::BufferCollectionConstraints`].
///
/// Returns `None` if `constraints_list` is empty or the constraints cannot be combined. Callers
/// must ensure `ctx.is_secure_mem_ready()` is `true` whenever any entry requires secure memory
/// (debug-asserted internally).
pub fn combine_constraints(
    ctx: &mut dyn ConstraintsContext,
    mut constraints_list: Vec<ConstraintsEntry>,
) -> Option<fsysmem2::BufferCollectionConstraints> {
    fuchsia_trace::duration!(c"gfx", c"LogicalBufferCollection::CombineConstraints");
    if constraints_list.is_empty() {
        ctx.log_info("No constraints provided by any participant");
        return None;
    }

    if !is_min_buffer_size_specified_by_any_participant(&constraints_list) {
        ctx.log_error(
            "At least one participant must specify buffer_memory_constraints or \
             image_format_constraints that implies non-zero min buffer size.",
        );
        return None;
    }

    let mut acc = fsysmem2::BufferCollectionConstraints::default();
    let init_ok =
        check_sanitize_buffer_collection_constraints(ctx, CheckSanitizeStage::Initial, &mut acc);
    debug_assert!(init_ok);

    for mut entry in constraints_list.drain(..) {
        ctx.set_current_node(entry.node_id);
        let ok = check_sanitize_buffer_collection_constraints(
            ctx,
            CheckSanitizeStage::NotAggregated,
            &mut entry.constraints,
        ) && accumulate_constraint_buffer_collection(ctx, &mut acc, entry.constraints);
        ctx.set_current_node(None);
        if !ok {
            return None;
        }
    }

    // Fold deprecated `required_max_size` into `required_max_size_list` and deduplicate dominated
    // entries to minimize the chance of exceeding
    // `MAX_COUNT_IMAGE_FORMAT_CONSTRAINTS_REQUIRED_MAX_SIZE_LIST`.
    if let Some(ifcs) = acc.image_format_constraints.as_mut() {
        for ifc in ifcs.iter_mut() {
            let req_max = ifc.required_max_size.expect("required_max_size defaulted");
            let list =
                ifc.required_max_size_list.as_mut().expect("required_max_size_list defaulted");
            if req_max.width != 0 && req_max.height != 0 {
                // Until `required_max_size` is removed (replaced by `required_max_size_list`),
                // intentionally copy (without clearing) the aggregated `required_max_size` into
                // `required_max_size_list`; `required_max_size` retains its meaning in server
                // responses for backwards compatibility.
                list.push(req_max);
            }

            let mut old_list = std::mem::take(list);
            let mut new_list: Vec<fmath::SizeU> = Vec::with_capacity(old_list.len());
            let redundant_with_list = |slice: &[fmath::SizeU], candidate: fmath::SizeU| {
                slice.iter().any(|o| o.width >= candidate.width && o.height >= candidate.height)
            };
            while let Some(candidate) = old_list.pop() {
                if redundant_with_list(&old_list, candidate)
                    || redundant_with_list(&new_list, candidate)
                {
                    continue;
                }
                new_list.push(candidate);
            }
            // Canonicalize ordering so repeated `combine_constraints` calls (such as `AttachToken`,
            // `GetVmoInfo`, and `must_match_vmo` checks with reordered or subset lists) produce
            // identical `SingleBufferSettings` regardless of participant entry order.
            new_list.sort_by_key(|s| (s.width, s.height));
            *list = new_list;

            if list.len()
                > fsysmem2::MAX_COUNT_IMAGE_FORMAT_CONSTRAINTS_REQUIRED_MAX_SIZE_LIST as usize
            {
                // Intentionally fail `combine_constraints` outright rather than pruning this
                // format entry: exceeding the limit is a FIDL encoding restriction rather than
                // constraint incompatibility, and selecting the winning format before checking
                // would complicate overall sequencing for an unlikely edge case (likely a client
                // under development doing something unintentional).
                ctx.log_error(&format!(
                    "required_max_size_list from server has too many entries for fidl: {}",
                    list.len()
                ));
                return None;
            }
        }
    }

    debug_assert!(
        !acc.buffer_memory_constraints.as_ref().and_then(|b| b.secure_required).unwrap_or(false)
            || ctx.is_secure_mem_ready(),
        "combine_constraints called too soon before is_secure_mem_ready()"
    );

    if !check_sanitize_buffer_collection_constraints(ctx, CheckSanitizeStage::Aggregated, &mut acc)
    {
        return None;
    }

    if ctx.is_verbose_logging() {
        ctx.log_info("After combining constraints:");
        log_constraints(ctx, None, &acc);
    }

    Some(acc)
}

fn check_sanitize_buffer_usage(
    ctx: &dyn ConstraintsContext,
    stage: CheckSanitizeStage,
    usage: &mut fsysmem2::BufferUsage,
) -> bool {
    let none = *usage.none.get_or_insert(0);
    let cpu = *usage.cpu.get_or_insert(0);
    let vulkan = *usage.vulkan.get_or_insert(0);
    let display = *usage.display.get_or_insert(0);
    let video = *usage.video.get_or_insert(0);

    match stage {
        CheckSanitizeStage::Initial => {}
        CheckSanitizeStage::NotAggregated => {
            if none == 0 && cpu == 0 && vulkan == 0 && display == 0 && video == 0 {
                ctx.log_error("At least one usage bit must be set by a participant.");
                return false;
            }
            if none != 0 {
                if cpu != 0 || vulkan != 0 || display != 0 || video != 0 {
                    ctx.log_error(
                        "A participant indicating 'none' usage can't specify any other usage.",
                    );
                    return false;
                }
                if (none & fsysmem2::NONE_USAGE_PERMIT_ALLOCATION) != 0
                    && (none & fsysmem2::NONE_USAGE) == 0
                {
                    ctx.log_error("NONE_USAGE_PERMIT_ALLOCATION requires NONE_USAGE");
                    return false;
                }
            }
        }
        CheckSanitizeStage::Aggregated => {
            if !is_none_usage_permit_allocation(usage)
                && cpu == 0
                && vulkan == 0
                && display == 0
                && video == 0
            {
                ctx.log_error(
                    "At least one non-'none' usage bit must be set across all participants.",
                );
                return false;
            }
        }
    }
    true
}

fn default_pixel_format_modifier(
    pf: fimages2::PixelFormat,
    buffer_usage: &fsysmem2::BufferUsage,
) -> fimages2::PixelFormatModifier {
    if pf == fimages2::PixelFormat::DoNotCare {
        // `PixelFormat::DoNotCare` with an unset `pixel_format_modifier` implies
        // `PixelFormatModifier::DoNotCare`. A client that wants to constrain the modifier can set
        // `pixel_format_modifier` explicitly.
        fimages2::PixelFormatModifier::DoNotCare
    } else if is_any_usage(buffer_usage) {
        // When `pixel_format != DoNotCare`, `Linear` is the default when there is any usage. A
        // client with usage that doesn't care about tiling must explicitly pass
        // `PixelFormatModifier::DoNotCare` instead of leaving `pixel_format_modifier` unset.
        fimages2::PixelFormatModifier::Linear
    } else {
        // A client with no usage and unset modifier does not prevent tiled formats.
        fimages2::PixelFormatModifier::DoNotCare
    }
}

fn flatten_pixel_format_and_modifiers(
    ctx: &dyn ConstraintsContext,
    buffer_usage: &fsysmem2::BufferUsage,
    constraints: &mut fsysmem2::BufferCollectionConstraints,
) -> bool {
    let ifcs = constraints.image_format_constraints.as_mut().unwrap();
    if !ifcs
        .iter()
        .any(|ifc| ifc.pixel_format_and_modifiers.as_ref().is_some_and(|v| !v.is_empty()))
    {
        for (i, ifc) in ifcs.iter_mut().enumerate() {
            ifc.pixel_format_and_modifiers = None;
            let Some(pf) = ifc.pixel_format else {
                if ifc.pixel_format_modifier.is_some() {
                    ctx.log_error(&format!(
                        "pixel_format must be set when pixel_format_modifier is set - index: {i}"
                    ));
                } else {
                    ctx.log_error(&format!(
                        "pixel_format must be set when zero pixel_format_and_modifiers - index: {i}"
                    ));
                }
                return false;
            };
            ifc.pixel_format_modifier
                .get_or_insert_with(|| default_pixel_format_modifier(pf, buffer_usage));
        }
        return true;
    }

    let src = std::mem::take(ifcs);
    let expanded_capacity: usize = src
        .iter()
        .map(|ifc| {
            ifc.pixel_format_and_modifiers.as_ref().map_or(0, Vec::len)
                + usize::from(ifc.pixel_format.is_some())
        })
        .sum();
    let dst = ifcs;
    dst.reserve(expanded_capacity);

    for (i, mut ifc) in src.into_iter().enumerate() {
        if ifc.pixel_format.is_none() {
            if ifc.pixel_format_modifier.is_some() {
                ctx.log_error(&format!(
                    "pixel_format must be set when pixel_format_modifier is set - index: {i}"
                ));
                return false;
            }
            if ifc.pixel_format_and_modifiers.as_ref().is_none_or(|v| v.is_empty()) {
                ctx.log_error(&format!(
                    "pixel_format must be set when zero pixel_format_and_modifiers - index: {i}"
                ));
                return false;
            }
        }

        if let Some(pf) = ifc.pixel_format {
            ifc.pixel_format_modifier
                .get_or_insert_with(|| default_pixel_format_modifier(pf, buffer_usage));
        }

        let Some(mut pfms) = ifc.pixel_format_and_modifiers.take() else {
            debug_assert!(ifc.pixel_format.is_some());
            debug_assert!(ifc.pixel_format_modifier.is_some());
            dst.push(ifc);
            continue;
        };

        if let Some(pf) = ifc.pixel_format.take() {
            let pfm = ifc.pixel_format_modifier.take().expect("modifier defaulted above");
            pfms.push(fsysmem2::PixelFormatAndModifier {
                pixel_format: pf,
                pixel_format_modifier: pfm,
            });
        }

        debug_assert!(ifc.pixel_format.is_none());
        debug_assert!(ifc.pixel_format_modifier.is_none());
        debug_assert!(ifc.pixel_format_and_modifiers.is_none());
        debug_assert!(!pfms.is_empty());

        if pfms.len() == 1 {
            ifc.pixel_format = Some(pfms[0].pixel_format);
            ifc.pixel_format_modifier = Some(pfms[0].pixel_format_modifier);
            dst.push(ifc);
            continue;
        }

        for pfm in pfms {
            let mut new_ifc = ifc.clone();
            new_ifc.pixel_format = Some(pfm.pixel_format);
            new_ifc.pixel_format_modifier = Some(pfm.pixel_format_modifier);
            dst.push(new_ifc);
        }
    }

    true
}

/// Sanitizes defaults and checks constraint invariants for a given [`CheckSanitizeStage`].
///
/// Nearly all constraint checks must live under here or under `LogicalBufferCollection::allocate`
/// (NOT in the `accumulate_*` helpers), otherwise we could fail to notice a single participant
/// providing unsatisfiable constraints where no `accumulate_*` runs. Any check present in
/// `accumulate_*` is explicitly commented explaining why it is safe there.
fn check_sanitize_buffer_collection_constraints(
    ctx: &dyn ConstraintsContext,
    stage: CheckSanitizeStage,
    constraints: &mut fsysmem2::BufferCollectionConstraints,
) -> bool {
    let was_empty = *constraints == fsysmem2::BufferCollectionConstraints::default();
    let usage = constraints.usage.get_or_insert_with(Default::default);
    if was_empty {
        // Completely empty constraints convert to NONE_USAGE so they satisfy the non-empty usage
        // check without constraining anything.
        usage.none.get_or_insert(fsysmem2::NONE_USAGE);
    }
    constraints.min_buffer_count_for_camping.get_or_insert(0);
    constraints.min_buffer_count_for_dedicated_slack.get_or_insert(0);
    constraints.min_buffer_count_for_shared_slack.get_or_insert(0);
    constraints.min_buffer_count.get_or_insert(0);
    constraints.max_buffer_count.get_or_insert(u32::MAX);
    debug_assert!(
        constraints.buffer_memory_constraints.is_some() || stage != CheckSanitizeStage::Aggregated
    );
    constraints.buffer_memory_constraints.get_or_insert_with(Default::default);
    // Defaulting to an empty `Vec` treats an empty vector from a client identically to unset. The
    // tradeoff is we must carefully distinguish 1 -> 0 elimination (an error) from 0-from-the-start
    // (permitted for raw buffers).
    constraints.image_format_constraints.get_or_insert_with(Vec::new);

    if !check_sanitize_buffer_usage(ctx, stage, constraints.usage.as_mut().unwrap()) {
        ctx.log_error("CheckSanitizeBufferUsage() failed");
        return false;
    }
    if constraints.max_buffer_count.unwrap() == 0 {
        ctx.log_error("max_buffer_count == 0");
        return false;
    }
    if constraints.min_buffer_count.unwrap() > constraints.max_buffer_count.unwrap() {
        ctx.log_error("min_buffer_count > max_buffer_count");
        return false;
    }

    let usage_snapshot = constraints.usage.clone().unwrap();
    if !check_sanitize_buffer_memory_constraints(
        ctx,
        stage,
        &usage_snapshot,
        constraints.buffer_memory_constraints.as_mut().unwrap(),
    ) {
        return false;
    }

    if stage != CheckSanitizeStage::Aggregated {
        let bmc = constraints.buffer_memory_constraints.as_ref().unwrap();
        if is_cpu_usage(&usage_snapshot) {
            if !is_cpu_access_supported(bmc) {
                ctx.log_error("IsCpuUsage() && !IsCpuAccessSupported()");
                return false;
            }
            // From a single participant, reject `secure_required` in combination with CPU usage,
            // since CPU usage isn't possible given secure memory.
            if bmc.secure_required.unwrap() {
                ctx.log_error("IsCpuUsage() && secure_required");
                return false;
            }
            // It's fine if a participant sets CPU usage while also permitting the `Inaccessible`
            // domain and possibly `is_secure_permitted()`. In that case the participant is
            // expected to inspect `coherency_domain` and `is_secure` and avoid attempting CPU
            // access on the VMOs.
        }
        if bmc.secure_required.unwrap() && is_cpu_access_supported(bmc) {
            // A little picky, but easier to relax later than tighten later.
            ctx.log_error("secure_required && IsCpuAccessSupported()");
            return false;
        }
    }

    // Always pre-flatten `pixel_format_and_modifiers` rather than making aggregation aware of it
    // directly, which would significantly increase constraint aggregation complexity.
    if stage == CheckSanitizeStage::NotAggregated
        && !flatten_pixel_format_and_modifiers(ctx, &usage_snapshot, constraints)
    {
        return false;
    }

    let ifcs = constraints.image_format_constraints.as_mut().unwrap();
    let mut i = 0;
    while i < ifcs.len() {
        if !check_sanitize_image_format_constraints(ctx, stage, &usage_snapshot, &mut ifcs[i]) {
            if stage != CheckSanitizeStage::Aggregated {
                return false;
            }
            if ctx.should_log_info() {
                let fmt = sanitized_pixel_format_and_modifier(&ifcs[i]);
                ctx.log_info(&format!(
                    "removing incompatible aggregated format: pixel_format: {} \
                     pixel_format_modifier: {:#x}",
                    fmt.pixel_format.into_primitive(),
                    fmt.pixel_format_modifier.into_primitive()
                ));
            }
            ifcs.swap_remove(i);
            // 1 -> 0 is an error (unlike initially 0).
            if ifcs.is_empty() {
                ctx.log_error(
                    "after removing incompatible aggregated format(s), zero formats remaining",
                );
                return false;
            }
            continue;
        }
        i += 1;
    }

    if stage == CheckSanitizeStage::Aggregated {
        // Filter out any remaining PixelFormatAndModifier DoNotCare(s).
        let mut i = 0;
        while i < ifcs.len() {
            let fmt = sanitized_pixel_format_and_modifier(&ifcs[i]);
            if !is_pixel_format_and_modifier_at_least_partly_do_not_care(&fmt) {
                i += 1;
                continue;
            }
            if ctx.should_log_info() {
                ctx.log_info(&format!(
                    "per-PixelFormatAndModifier, at least one participant must specify specific value \
                     (not DoNotCare) for each field - removing format: {} {:#x}",
                    fmt.pixel_format.into_primitive(),
                    fmt.pixel_format_modifier.into_primitive()
                ));
            }
            ifcs.swap_remove(i);
            // 1 -> 0 is an error (unlike initially 0).
            if ifcs.is_empty() {
                // By design, sysmem does not arbitrarily pick a pixel format without any
                // participant specifying concrete pixel format constraints, as doing so would
                // cause silent behavior changes whenever new values are added to `PixelFormat`.
                ctx.log_error(
                    "after removing format(s) with remaining DoNotCare(s), zero \
                     PixelFormatAndModifier(s) remaining",
                );
                return false;
            }
        }

        // Filter out formats that still only have ColorSpace::DoNotCare.
        let mut i = 0;
        while i < ifcs.len() {
            let is_cs_dnc =
                is_color_space_array_do_not_care(ifcs[i].color_spaces.as_deref().unwrap())
                    .expect("color_spaces already validated");
            if is_cs_dnc {
                // Active participants (producers and consumers) are required to specify concrete
                // `color_spaces` by design, with the only exception being `Passthrough`. Only
                // passive participants should use `ColorSpace::DoNotCare`. If an active participant
                // truly does not care, it can list all supported color spaces; in rare scenarios
                // where all participants genuinely pass through color space without sysmem
                // selecting one (and would otherwise all specify `DoNotCare`), all participants
                // may instead agree on `ColorSpace::Passthrough`.
                if ctx.should_log_info() {
                    ctx.log_info(&format!(
                        "per-PixelFormat, at least one participant must specify ColorSpaceType != \
                         kDoNotCare - removing: pixel_format: {} pixel_format_modifier: {:#x}",
                        ifcs[i].pixel_format.unwrap().into_primitive(),
                        ifcs[i].pixel_format_modifier.map(|m| m.into_primitive()).unwrap_or(0)
                    ));
                }
                ifcs.swap_remove(i);
                // 1 -> 0 is an error (unlike initially 0).
                if ifcs.is_empty() {
                    // The preferred fix most of the time is specifying a concrete color space in
                    // at least one participant; only if truly necessary, all participants can use
                    // `ColorSpace::Passthrough` instead (see comment above).
                    ctx.log_error(
                        "after removing format(s) that remained ColorSpace kDoNotCare, zero \
                         formats remaining",
                    );
                    return false;
                }
                continue;
            }
            i += 1;
        }

        // Select the single best-ranked color space per image format constraint.
        for ifc in ifcs.iter_mut() {
            if let Some(color_spaces) = ifc.color_spaces.as_mut() {
                let mut best = fimages2::ColorSpace::Invalid;
                for &cs in color_spaces.iter() {
                    if color_space_ranking(best) > color_space_ranking(cs) {
                        best = cs;
                    }
                }
                if color_spaces.is_empty() {
                    color_spaces.push(best);
                } else {
                    color_spaces[0] = best;
                    color_spaces.truncate(1);
                }
            }
        }
    }

    if stage == CheckSanitizeStage::NotAggregated
        && !check_no_duplicate_or_combineable_formats(ctx, ifcs)
    {
        return false;
    }

    true
}

/// Validates that a single participant's flattened `image_format_constraints` contains neither
/// identical `(pixel_format, pixel_format_modifier)` entries nor distinct entries that are
/// mutually combineable.
///
/// Uses `HashSet` indexing for O(F) checking over concrete formats instead of O(F^2) pairwise
/// scans, while preserving exact pairwise `is_pixel_format_and_modifier_combineable` semantics.
fn check_no_duplicate_or_combineable_formats(
    ctx: &dyn ConstraintsContext,
    ifcs: &[fsysmem2::ImageFormatConstraints],
) -> bool {
    if ifcs.len() <= 1 {
        return true;
    }

    // For small format lists (the common case for single- and few-format participants), a
    // zero-allocation pairwise scan avoids `HashSet` heap allocation and `SipHasher13` overhead.
    const SMALL_FORMAT_LIST_THRESHOLD: usize = 8;

    let log_identical = |pfm: &fsysmem2::PixelFormatAndModifier| {
        // Can happen if a client explicitly sends duplicates, or implicitly after
        // default-modifier expansion (e.g., `NONE_USAGE` + unset modifier expanding to
        // `DoNotCare` alongside another entry with explicit `DoNotCare`).
        ctx.log_error(&format!(
            "image formats are identical: {} {:#x} and {} {:#x}",
            pfm.pixel_format.into_primitive(),
            pfm.pixel_format_modifier.into_primitive(),
            pfm.pixel_format.into_primitive(),
            pfm.pixel_format_modifier.into_primitive()
        ));
    };

    let log_combineable = |a: &fsysmem2::PixelFormatAndModifier,
                           b: &fsysmem2::PixelFormatAndModifier| {
        // Reject two entries from a single participant that can combine-e.g., one strictly less
        // picky entry covering another, `(DoNotCare, DoNotCare)` paired with anything else, or
        // `(foo, DoNotCare)` paired with `(DoNotCare, bar)`. Allowing these within one participant
        // breaks "pick-one" semantics (sysmem has no fallback priority among entries of one
        // participant). Clients needing prioritized fallback should use
        // `BufferCollectionTokenGroup`, or duplicate a token to send independent sets as separate
        // participants.
        ctx.log_error(&format!(
            "not permitted for two formats from the same participant to be combine-able: \
             {} {:#x} and {} {:#x}",
            a.pixel_format.into_primitive(),
            a.pixel_format_modifier.into_primitive(),
            b.pixel_format.into_primitive(),
            b.pixel_format_modifier.into_primitive()
        ));
    };

    if ifcs.len() <= SMALL_FORMAT_LIST_THRESHOLD {
        for i in 0..ifcs.len() {
            let a = sanitized_pixel_format_and_modifier(&ifcs[i]);
            for j in (i + 1)..ifcs.len() {
                let b = sanitized_pixel_format_and_modifier(&ifcs[j]);
                if a == b {
                    log_identical(&a);
                    return false;
                }
                if is_pixel_format_and_modifier_combineable(&a, &b) {
                    log_combineable(&a, &b);
                    return false;
                }
            }
        }
        return true;
    }

    let mut has_both_dnc = false;
    let mut pf_wildcards: HashSet<fimages2::PixelFormat> = HashSet::new();
    let mut mod_wildcards: HashSet<fimages2::PixelFormatModifier> = HashSet::new();
    let mut concrete: HashSet<(fimages2::PixelFormat, fimages2::PixelFormatModifier)> =
        HashSet::with_capacity(ifcs.len());

    for ifc in ifcs {
        let pfm = sanitized_pixel_format_and_modifier(ifc);
        let pf_dnc = pfm.pixel_format == fimages2::PixelFormat::DoNotCare;
        let mod_dnc = pfm.pixel_format_modifier == fimages2::PixelFormatModifier::DoNotCare;

        let is_duplicate = match (pf_dnc, mod_dnc) {
            (true, true) => {
                let dup = has_both_dnc;
                has_both_dnc = true;
                dup
            }
            (false, true) => !pf_wildcards.insert(pfm.pixel_format),
            (true, false) => !mod_wildcards.insert(pfm.pixel_format_modifier),
            (false, false) => !concrete.insert((pfm.pixel_format, pfm.pixel_format_modifier)),
        };

        if is_duplicate {
            log_identical(&pfm);
            return false;
        }
    }

    // Fast path: when no wildcards are present, distinct concrete formats are never combineable.
    if !has_both_dnc && pf_wildcards.is_empty() && mod_wildcards.is_empty() {
        return true;
    }

    if has_both_dnc && ifcs.len() > 1 {
        let both_dnc = fsysmem2::PixelFormatAndModifier {
            pixel_format: fimages2::PixelFormat::DoNotCare,
            pixel_format_modifier: fimages2::PixelFormatModifier::DoNotCare,
        };
        for ifc in ifcs {
            let other = sanitized_pixel_format_and_modifier(ifc);
            if other != both_dnc && is_pixel_format_and_modifier_combineable(&both_dnc, &other) {
                log_combineable(&both_dnc, &other);
                return false;
            }
        }
    }

    for &(pf, pm) in &concrete {
        let c_pfm =
            fsysmem2::PixelFormatAndModifier { pixel_format: pf, pixel_format_modifier: pm };
        if pf_wildcards.contains(&pf) {
            let w = fsysmem2::PixelFormatAndModifier {
                pixel_format: pf,
                pixel_format_modifier: fimages2::PixelFormatModifier::DoNotCare,
            };
            if is_pixel_format_and_modifier_combineable(&c_pfm, &w) {
                log_combineable(&c_pfm, &w);
                return false;
            }
        }
        if mod_wildcards.contains(&pm) {
            let w = fsysmem2::PixelFormatAndModifier {
                pixel_format: fimages2::PixelFormat::DoNotCare,
                pixel_format_modifier: pm,
            };
            if is_pixel_format_and_modifier_combineable(&c_pfm, &w) {
                log_combineable(&c_pfm, &w);
                return false;
            }
        }
    }

    for &pf in &pf_wildcards {
        let a = fsysmem2::PixelFormatAndModifier {
            pixel_format: pf,
            pixel_format_modifier: fimages2::PixelFormatModifier::DoNotCare,
        };
        for &pm in &mod_wildcards {
            let b = fsysmem2::PixelFormatAndModifier {
                pixel_format: fimages2::PixelFormat::DoNotCare,
                pixel_format_modifier: pm,
            };
            if is_pixel_format_and_modifier_combineable(&a, &b) {
                log_combineable(&a, &b);
                return false;
            }
        }
    }

    true
}

fn check_sanitize_heap(ctx: &dyn ConstraintsContext, heap: &mut fsysmem2::Heap) -> bool {
    if heap.heap_type.is_none() {
        ctx.log_error("heap_type field must be set");
        return false;
    }
    heap.id.get_or_insert(0);
    true
}

fn check_sanitize_buffer_memory_constraints(
    ctx: &dyn ConstraintsContext,
    stage: CheckSanitizeStage,
    buffer_usage: &fsysmem2::BufferUsage,
    constraints: &mut fsysmem2::BufferMemoryConstraints,
) -> bool {
    if stage != CheckSanitizeStage::Aggregated {
        if let Some(alignment) = constraints.min_physical_base_alignment {
            if !constraints.physically_contiguous_required.unwrap_or(false) {
                ctx.log_error(
                    "constraints.min_physical_base_alignment field set when \
                     physically_contiguous_required un-set or false",
                );
                return false;
            }
            if alignment == 0 {
                ctx.log_error("constraints.min_physical_base_alignment field must not be set to 0");
                return false;
            }
            if !alignment.is_power_of_two() {
                ctx.log_error(
                    "constraints.min_physical_base_alignment must be a power of 2 if set",
                );
                return false;
            }
        }
    }
    constraints.min_size_bytes.get_or_insert(0);
    constraints.max_size_bytes.get_or_insert(u64::MAX);
    let phys_contig = *constraints.physically_contiguous_required.get_or_insert(false);
    if phys_contig {
        constraints.min_physical_base_alignment.get_or_insert(1);
    }
    let secure_req = *constraints.secure_required.get_or_insert(false);
    let cpu_usage = buffer_usage.cpu.unwrap_or(0);
    // The CPU domain is supported by default unless `secure_required`.
    constraints.cpu_domain_supported.get_or_insert(!secure_req);
    // If `!usage.cpu`, the participant doesn't care about domain, so default to supporting RAM
    // (unless `secure_required`) and `Inaccessible`. Only applies when the participant left these
    // fields unset.
    constraints.ram_domain_supported.get_or_insert(!secure_req && cpu_usage == 0);
    constraints.inaccessible_domain_supported.get_or_insert(cpu_usage == 0);

    if stage != CheckSanitizeStage::Aggregated
        && constraints.permitted_heaps.as_ref().is_some_and(|v| v.is_empty())
    {
        ctx.log_error("constraints.has_heap_permitted() && constraints.heap_permitted().empty()");
        return false;
    }
    // TODO(https://fxbug.dev/587282662): When 0 heaps specified, constrain heap list based on other constraints.
    // For now 0 heaps means any heap.
    let heaps = constraints.permitted_heaps.get_or_insert_with(Vec::new);
    debug_assert!(stage != CheckSanitizeStage::Initial || heaps.is_empty());
    for heap in heaps.iter_mut() {
        if !check_sanitize_heap(ctx, heap) {
            return false;
        }
    }

    if constraints.min_size_bytes.unwrap() > constraints.max_size_bytes.unwrap() {
        ctx.log_error("min_size_bytes > max_size_bytes");
        return false;
    }

    // When `secure_required && !is_secure_mem_ready()` during `NotAggregated`, defer this check
    // until `is_secure_mem_ready()` becomes true (`combine_constraints` is only called once
    // `!secure_required || is_secure_mem_ready()`).
    debug_assert!(
        stage != CheckSanitizeStage::Aggregated
            || !constraints.secure_required.unwrap()
            || ctx.is_secure_mem_ready()
    );
    if constraints.secure_required.unwrap()
        && ctx.is_secure_mem_ready()
        && !is_secure_permitted(ctx, constraints)
    {
        ctx.log_error("secure memory required but not permitted");
        return false;
    }

    true
}

fn check_sanitize_image_format_constraints(
    ctx: &dyn ConstraintsContext,
    stage: CheckSanitizeStage,
    _buffer_usage: &fsysmem2::BufferUsage,
    constraints: &mut fsysmem2::ImageFormatConstraints,
) -> bool {
    debug_assert_ne!(stage, CheckSanitizeStage::Initial);
    debug_assert!(constraints.pixel_format.is_some());
    debug_assert!(constraints.pixel_format_modifier.is_some());

    if constraints.pixel_format.unwrap() == fimages2::PixelFormat::Invalid {
        ctx.log_error("PixelFormat INVALID not allowed");
        return false;
    }
    if constraints.pixel_format_modifier.unwrap() == fimages2::PixelFormatModifier::Invalid {
        ctx.log_error("pixel_format_modifier kFormatModifierInvalid not allowed");
        return false;
    }

    constraints.color_spaces.get_or_insert_with(Vec::new);
    constraints.min_size.get_or_insert(fmath::SizeU { width: 0, height: 0 });
    constraints.max_size.get_or_insert(fmath::SizeU { width: u32::MAX, height: u32::MAX });
    constraints.min_bytes_per_row.get_or_insert(0);
    constraints.max_bytes_per_row.get_or_insert(u32::MAX);
    constraints.max_width_times_height.get_or_insert(u64::MAX);

    let size_align =
        *constraints.size_alignment.get_or_insert(fmath::SizeU { width: 1, height: 1 });
    if !size_align.width.is_power_of_two() {
        ctx.log_error("non-power-of-2 size_alignment.width not supported");
        return false;
    }
    if !size_align.height.is_power_of_two() {
        ctx.log_error("non-power-of-2 size_alignment.height not supported");
        return false;
    }
    {
        let min_size = constraints.min_size.as_mut().unwrap();
        min_size.width = min_size.width.max(size_align.width);
        min_size.height = min_size.height.max(size_align.height);
    }

    constraints.display_rect_alignment.get_or_insert(fmath::SizeU { width: 1, height: 1 });
    constraints.required_min_size.get_or_insert(fmath::SizeU { width: u32::MAX, height: u32::MAX });
    constraints.required_max_size.get_or_insert(fmath::SizeU { width: 0, height: 0 });

    debug_assert!(
        stage != CheckSanitizeStage::Aggregated || constraints.required_max_size_list.is_some()
    );
    if stage != CheckSanitizeStage::Aggregated {
        constraints.required_max_size_list.get_or_insert_with(Vec::new);
    }
    for req_max in constraints.required_max_size_list.as_deref().unwrap() {
        if req_max.width == 0 || req_max.height == 0 {
            ctx.log_error(&format!(
                "both required_max_size.width and height must not be 0 - from client: {{{}, {}}}",
                req_max.width, req_max.height
            ));
            return false;
        }
    }

    // "Packed" by default (e.g., `B8G8R8` 3 bytes per pixel may have zero padding per row, so the
    // next row can start at an odd byte offset).
    let bpr_div = *constraints.bytes_per_row_divisor.get_or_insert(1);
    if bpr_div == 0 {
        ctx.log_error("bytes_per_row_divisor set to 0 not permitted");
        return false;
    }
    constraints.require_bytes_per_row_at_pixel_boundary.get_or_insert(false);
    constraints.start_offset_divisor.get_or_insert(1);
    constraints.pad_for_block_size.get_or_insert(fmath::SizeU { width: 1, height: 1 });
    constraints.pad_beyond_image_size_bytes.get_or_insert(0);

    let pad_block = constraints.pad_for_block_size.unwrap();
    if !pad_block.width.is_power_of_two() {
        ctx.log_error(&format!(
            "pad_for_block_size.width must be power of 2 - not {}",
            pad_block.width
        ));
        return false;
    }
    if !pad_block.height.is_power_of_two() {
        ctx.log_error(&format!(
            "pad_for_block_size.height must be power of 2 - not {}",
            pad_block.height
        ));
        return false;
    }

    let pfm = sanitized_pixel_format_and_modifier(constraints);
    let is_format_dnc = is_pixel_format_and_modifier_at_least_partly_do_not_care(&pfm);
    if pad_block.width > 1 || pad_block.height > 1 {
        if pfm.pixel_format == fimages2::PixelFormat::DoNotCare {
            ctx.log_error(
                "pad_for_block_size not currently supported with PixelFormat::kDoNotCare",
            );
            return false;
        }
        if pfm.pixel_format_modifier == fimages2::PixelFormatModifier::DoNotCare {
            ctx.log_error(
                "pad_for_block_size not currently supported with PixelFormatModifier::kDoNotCare",
            );
            return false;
        }
        if pfm.pixel_format_modifier != fimages2::PixelFormatModifier::Linear {
            ctx.log_error(
                "pad_for_block_size currently only supported for PixelFormatModifier.Linear",
            );
            return false;
        }
    }

    if !is_format_dnc {
        if !image_format::is_supported(&pfm) {
            ctx.log_error(&format!(
                "Unsupported pixel format - pixel_format: {} pixel_format_modifier: {:#x}",
                pfm.pixel_format.into_primitive(),
                pfm.pixel_format_modifier.into_primitive()
            ));
            return false;
        }
        if (pad_block.width > 1 || pad_block.height > 1)
            && !image_format::is_non_tiled_single_plane(&pfm)
        {
            ctx.log_error(
                "pad_for_block_size currently requires ImageFormatIsNonTiledSinglePlane()",
            );
            return false;
        }
        let stride_bytes_per_width_pixel =
            image_format::stride_bytes_per_width_pixel(&pfm).expect("supported format");
        let sample_alignment = image_format::sample_alignment(&pfm).expect("supported format");
        let format_row_bytes_divisor =
            image_format::row_bytes_min_divisor(&pfm).expect("supported format");
        let pixel_boundary_divisor = if constraints.require_bytes_per_row_at_pixel_boundary.unwrap()
        {
            stride_bytes_per_width_pixel
        } else {
            1
        };

        {
            let sa = constraints.size_alignment.as_mut().unwrap();
            sa.width = sa
                .width
                .max(image_format::surface_width_min_divisor(&pfm).expect("supported format"));
            sa.height = sa
                .height
                .max(image_format::surface_height_min_divisor(&pfm).expect("supported format"));
        }

        for divisor in [sample_alignment, format_row_bytes_divisor, pixel_boundary_divisor] {
            let Some(lcm) = checked_lcm_u32(constraints.bytes_per_row_divisor.unwrap(), divisor)
            else {
                ctx.log_error("!combine_bytes_per_row_divisor_result.is_ok()");
                return false;
            };
            constraints.bytes_per_row_divisor = Some(lcm);
        }

        // Padding for block size is active whenever `width > 1` or `height > 1`; force
        // `bytes_per_row_divisor` to a multiple of `stride_bytes_per_width_pixel *
        // pad_for_block_size.width` (even when `width == 1` and `height > 1`) to prevent a
        // block-writing producer from clobbering valid pixels at the start of the next row (each
        // block "pixel" needs its own memory location). Applied even for read-only participants to
        // avoid unnecessary complexity, and `padded_size_from_block_size` relies on this alignment
        // when computing padding via `image_format::image_size`. Enforced here (including for
        // single-participant collections where `accumulate_*` does not run) before
        // `min_bytes_per_row` / `max_bytes_per_row` rounding and validation below.
        if pad_block.width > 1 || pad_block.height > 1 {
            let Some(block_width_in_bytes) =
                stride_bytes_per_width_pixel.checked_mul(pad_block.width)
            else {
                ctx.log_error("stride_bytes_per_width_pixel * pad_for_block_size.width overflow");
                return false;
            };
            let Some(lcm) =
                checked_lcm_u32(constraints.bytes_per_row_divisor.unwrap(), block_width_in_bytes)
            else {
                ctx.log_error(
                    "bytes_per_row_divisor LCM with pad_for_block_size block width in bytes \
                     overflowed",
                );
                return false;
            };
            constraints.bytes_per_row_divisor = Some(lcm);
        }

        constraints.start_offset_divisor =
            Some(constraints.start_offset_divisor.unwrap().max(sample_alignment));
        constraints.min_bytes_per_row = Some(
            constraints.min_bytes_per_row.unwrap().max(constraints.bytes_per_row_divisor.unwrap()),
        );
    }

    // Round min bounds up to avoid requiring clients to round up when using a min as-is. This must
    // happen after alignment/divisor adjustments above and before `min > max` checks below.
    {
        let sa = constraints.size_alignment.unwrap();
        let min_s = constraints.min_size.as_mut().unwrap();
        let Some(w) = check_round_up_u32(min_s.width, sa.width) else {
            ctx.log_error("min_size.width round_up overflow");
            return false;
        };
        let Some(h) = check_round_up_u32(min_s.height, sa.height) else {
            ctx.log_error("min_size.height round_up overflow");
            return false;
        };
        min_s.width = w;
        min_s.height = h;
    }
    let Some(min_bpr) = check_round_up_u32(
        constraints.min_bytes_per_row.unwrap(),
        constraints.bytes_per_row_divisor.unwrap(),
    ) else {
        ctx.log_error("min_bytes_per_row round_up overflow");
        return false;
    };
    constraints.min_bytes_per_row = Some(min_bpr);

    // Round finite max bounds down so we don't claim a non-conformant max is supported. `u32::MAX`
    // (`0xFFFF_FFFF`) is intentionally left untouched despite being odd, since it is the documented
    // default sentinel when no explicit max is specified and clients may check for it.
    {
        let sa = constraints.size_alignment.unwrap();
        let max_s = constraints.max_size.as_mut().unwrap();
        if max_s.width != u32::MAX {
            let Some(w) = check_round_down_u32(max_s.width, sa.width) else {
                ctx.log_error("max_size.width round_down overflow");
                return false;
            };
            max_s.width = w;
        }
        if max_s.height != u32::MAX {
            let Some(h) = check_round_down_u32(max_s.height, sa.height) else {
                ctx.log_error("max_size.height round_down overflow");
                return false;
            };
            max_s.height = h;
        }
    }
    if constraints.max_bytes_per_row.unwrap() != u32::MAX {
        let Some(max_bpr) = check_round_down_u32(
            constraints.max_bytes_per_row.unwrap(),
            constraints.bytes_per_row_divisor.unwrap(),
        ) else {
            ctx.log_error("max_bytes_per_row round_down overflow");
            return false;
        };
        constraints.max_bytes_per_row = Some(max_bpr);
    }

    if constraints.color_spaces.as_ref().is_none_or(|v| v.is_empty()) {
        ctx.log_error("color_spaces.empty() not allowed");
        return false;
    }

    let min_s = constraints.min_size.unwrap();
    let max_s = constraints.max_size.unwrap();
    if min_s.width > max_s.width {
        ctx.log_error("min_size.width > max_size.width");
        return false;
    }
    if min_s.height > max_s.height {
        ctx.log_error("min_size.height > max_size.height");
        return false;
    }
    if constraints.min_bytes_per_row.unwrap() > constraints.max_bytes_per_row.unwrap() {
        ctx.log_error("min_bytes_per_row > max_bytes_per_row");
        return false;
    }

    // Evaluate `minimum_row_bytes` after alignment rounding and `min <= max` checks so those
    // report more specific errors first and row-byte checks see rounded bounds.
    if !is_format_dnc {
        debug_assert!(min_s.width > 0);
        let Ok(minimum_row_bytes) = image_format::minimum_row_bytes(constraints, min_s.width)
        else {
            ctx.log_error(&format!(
                "ImageFormatMinimumRowBytesChecked() failed for min_size.width={} (e.g. > \
                 max_bytes_per_row {} or overflow)",
                min_s.width,
                constraints.max_bytes_per_row.unwrap()
            ));
            return false;
        };
        let new_min_bpr = constraints.min_bytes_per_row.unwrap().max(minimum_row_bytes);
        constraints.min_bytes_per_row = Some(new_min_bpr);
        debug_assert_eq!(new_min_bpr % constraints.bytes_per_row_divisor.unwrap(), 0);
        debug_assert!(new_min_bpr <= constraints.max_bytes_per_row.unwrap());
    }

    let Some(min_w_times_h) = min_s.width.checked_mul(min_s.height) else {
        ctx.log_error("min_size.width * min_size.height failed");
        return false;
    };
    if u64::from(min_w_times_h) > constraints.max_width_times_height.unwrap() {
        ctx.log_error("min_width_times_min_height > max_width_times_height");
        return false;
    }

    let disp_align = constraints.display_rect_alignment.unwrap();
    if !disp_align.width.is_power_of_two() {
        ctx.log_error("non-power-of-2 display_rect_alignment.width not supported");
        return false;
    }
    if !disp_align.height.is_power_of_two() {
        ctx.log_error("non-power-of-2 display_rect_alignment.height not supported");
        return false;
    }

    let start_div = constraints.start_offset_divisor.unwrap();
    if !start_div.is_power_of_two() {
        ctx.log_error("non-power-of-2 start_offset_divisor not supported");
        return false;
    }
    if start_div > zx::system_get_page_size() {
        ctx.log_error(
            "support for start_offset_divisor > zx_system_get_page_size() not yet implemented",
        );
        return false;
    }

    let Ok(is_cs_dnc) =
        is_color_space_array_do_not_care(constraints.color_spaces.as_deref().unwrap())
    else {
        ctx.log_error("malformed color_spaces re. DO_NOT_CARE");
        return false;
    };

    if !is_format_dnc && !is_cs_dnc {
        for &cs in constraints.color_spaces.as_deref().unwrap() {
            if !image_format::is_supported_color_space_for_pixel_format(cs, &pfm) {
                ctx.log_error(&format!(
                    "!ImageFormatIsSupportedColorSpaceForPixelFormat() color_space: {} \
                     pixel_format: {} pixel_format_modifier: {:#x}",
                    cs.into_primitive(),
                    pfm.pixel_format.into_primitive(),
                    pfm.pixel_format_modifier.into_primitive()
                ));
                return false;
            }
        }
    }

    let req_min = constraints.required_min_size.unwrap();
    let req_max = constraints.required_max_size.unwrap();
    let req_max_list = constraints.required_max_size_list.as_deref().unwrap();

    if req_min.width == 0 {
        ctx.log_error("required_min_size.width == 0");
        return false;
    }
    if req_min.width < min_s.width {
        ctx.log_error("required_min_size.width < min_size.width");
        return false;
    }
    if req_max.width > max_s.width {
        ctx.log_error("required_max_size.width > max_size.width");
        return false;
    }
    for s in req_max_list {
        if s.width > max_s.width {
            ctx.log_error("required_max_size_list[n].width > max_size.width");
            return false;
        }
    }
    if req_min.height == 0 {
        ctx.log_error("required_min_size.height == 0");
        return false;
    }
    if req_min.height < min_s.height {
        ctx.log_error("required_min_size.height < min_size.height");
        return false;
    }
    if req_max.height > max_s.height {
        ctx.log_error("required_max_size.height > max_size.height");
        return false;
    }
    for s in req_max_list {
        if s.height > max_s.height {
            ctx.log_error("required_max_size_list[n].height > max_size.height");
            return false;
        }
    }

    if !is_format_dnc {
        if req_max.width > 0 {
            let effective_width = min_s.width.max(req_max.width);
            if image_format::minimum_row_bytes(constraints, effective_width).is_err() {
                ctx.log_error(&format!(
                    "ImageFormatMinimumRowBytesChecked() failed for required_max_size.width={} \
                     (effective_width={}, max_bytes_per_row={})",
                    req_max.width,
                    effective_width,
                    constraints.max_bytes_per_row.unwrap()
                ));
                return false;
            }
        }
        for s in req_max_list {
            let effective_width = min_s.width.max(s.width);
            if image_format::minimum_row_bytes(constraints, effective_width).is_err() {
                ctx.log_error(&format!(
                    "ImageFormatMinimumRowBytesChecked() failed for \
                     required_max_size_list[n].width={} (effective_width={}, \
                     max_bytes_per_row={})",
                    s.width,
                    effective_width,
                    constraints.max_bytes_per_row.unwrap()
                ));
                return false;
            }
        }
    }

    if pad_block.height > 1 {
        if max_s.width == u32::MAX {
            // Using blocks with `pad_for_block_size.height > 1` can incur up to a factor of
            // `pad_for_block_size.height` in space overhead without a bounded width, so the
            // participant must also set a reasonable `max_size.width` (2x-4x expected max).
            //
            // Setting `max_size.width` to `0xFFFF_FFFE` is an escape hatch for rare cases where
            // another guaranteed participant will set a lower max width and this participant
            // wants to defer to it (sysmem still fails aggregated `max_size.width >= 0x8000_0000`
            // below).
            ctx.log_error(
                "setting pad_for_block_size.height requires also setting max_size.width \
                 (2x - 4x of the expected actual usage max is an ok rule of thumb)",
            );
            return false;
        }
        if stage == CheckSanitizeStage::Aggregated && max_s.width >= 0x8000_0000 {
            // See comment above. Setting `max_size.width` to `0x7FFF_FFFF` is the escape hatch
            // when a participant knows the resulting `BufferMemorySettings.size_bytes` is small
            // enough that `pad_for_block_size.height - 1` extra rows won't be a problem.
            ctx.log_error(
                "setting pad_for_block_size.height requires also setting max_size.width, \
                 which it is, but max_size.width is still (very) excessive; high space \
                 overhead may occur",
            );
            return false;
        }
    }

    true
}

fn accumulate_constraints_buffer_usage(acc: &mut fsysmem2::BufferUsage, c: fsysmem2::BufferUsage) {
    *acc.none.as_mut().unwrap() |= c.none.unwrap();
    *acc.cpu.as_mut().unwrap() |= c.cpu.unwrap();
    *acc.vulkan.as_mut().unwrap() |= c.vulkan.unwrap();
    *acc.display.as_mut().unwrap() |= c.display.unwrap();
    *acc.video.as_mut().unwrap() |= c.video.unwrap();
}

fn accumulate_constraint_buffer_collection(
    ctx: &dyn ConstraintsContext,
    acc: &mut fsysmem2::BufferCollectionConstraints,
    c: fsysmem2::BufferCollectionConstraints,
) -> bool {
    accumulate_constraints_buffer_usage(acc.usage.as_mut().unwrap(), c.usage.unwrap());

    let Some(camping) = acc
        .min_buffer_count_for_camping
        .unwrap()
        .checked_add(c.min_buffer_count_for_camping.unwrap())
    else {
        ctx.log_error("min_buffer_count_for_camping overflowed");
        return false;
    };
    acc.min_buffer_count_for_camping = Some(camping);

    let Some(dedicated_slack) = acc
        .min_buffer_count_for_dedicated_slack
        .unwrap()
        .checked_add(c.min_buffer_count_for_dedicated_slack.unwrap())
    else {
        ctx.log_error("min_buffer_count_for_dedicated_slack overflowed");
        return false;
    };
    acc.min_buffer_count_for_dedicated_slack = Some(dedicated_slack);

    acc.min_buffer_count_for_shared_slack = Some(
        acc.min_buffer_count_for_shared_slack
            .unwrap()
            .max(c.min_buffer_count_for_shared_slack.unwrap()),
    );
    acc.min_buffer_count = Some(acc.min_buffer_count.unwrap().max(c.min_buffer_count.unwrap()));

    debug_assert_ne!(acc.max_buffer_count.unwrap(), 0);
    debug_assert_ne!(c.max_buffer_count.unwrap(), 0);
    acc.max_buffer_count = Some(acc.max_buffer_count.unwrap().min(c.max_buffer_count.unwrap()));

    if !accumulate_constraint_buffer_memory(
        ctx,
        acc.buffer_memory_constraints.as_mut().unwrap(),
        c.buffer_memory_constraints.unwrap(),
    ) {
        return false;
    }

    let acc_ifcs = acc.image_format_constraints.as_mut().unwrap();
    let c_ifcs = c.image_format_constraints.unwrap();
    if acc_ifcs.is_empty() {
        *acc_ifcs = c_ifcs;
    } else if !c_ifcs.is_empty() {
        if !accumulate_constraint_image_formats(ctx, acc_ifcs, c_ifcs) {
            return false;
        }
        debug_assert!(!acc_ifcs.is_empty());
    }

    true
}

fn accumulate_constraint_permitted_heaps(
    ctx: &dyn ConstraintsContext,
    acc: &mut Vec<fsysmem2::Heap>,
    c: &[fsysmem2::Heap],
) -> bool {
    debug_assert!(!acc.is_empty());
    let mut ai = 0;
    while ai < acc.len() {
        if c.iter().any(|h| h == &acc[ai]) {
            ai += 1;
        } else {
            acc.swap_remove(ai);
        }
    }
    if acc.is_empty() {
        ctx.log_error("Zero permitted heap overlap");
        return false;
    }
    true
}

fn accumulate_constraint_buffer_memory(
    ctx: &dyn ConstraintsContext,
    acc: &mut fsysmem2::BufferMemoryConstraints,
    c: fsysmem2::BufferMemoryConstraints,
) -> bool {
    // Don't permit 0 as the overall `min_size_bytes`; that would be nonsense. No particular
    // initiator should feel that it has to specify 1 in this field; that's just built into sysmem
    // instead. While a VMO will have a minimum actual size of page size, we do permit treating
    // buffers as if they're 1 byte, mainly for testing reasons, and to avoid any unnecessary
    // dependence or assumptions regarding page size.
    acc.min_size_bytes = Some(acc.min_size_bytes.unwrap().max(c.min_size_bytes.unwrap()).max(1u64));
    acc.max_size_bytes = Some(acc.max_size_bytes.unwrap().min(c.max_size_bytes.unwrap()));

    let phys_contig =
        acc.physically_contiguous_required.unwrap() || c.physically_contiguous_required.unwrap();
    acc.physically_contiguous_required = Some(phys_contig);
    if phys_contig {
        let acc_align = acc.min_physical_base_alignment.unwrap_or(1);
        let c_align = c.min_physical_base_alignment.unwrap_or(1);
        acc.min_physical_base_alignment = Some(acc_align.max(c_align));
    }

    acc.secure_required = Some(acc.secure_required.unwrap() || c.secure_required.unwrap());
    acc.ram_domain_supported =
        Some(acc.ram_domain_supported.unwrap() && c.ram_domain_supported.unwrap());
    acc.cpu_domain_supported =
        Some(acc.cpu_domain_supported.unwrap() && c.cpu_domain_supported.unwrap());
    acc.inaccessible_domain_supported = Some(
        acc.inaccessible_domain_supported.unwrap() && c.inaccessible_domain_supported.unwrap(),
    );

    let acc_heaps = acc.permitted_heaps.as_mut().unwrap();
    let c_heaps = c.permitted_heaps.unwrap();
    if acc_heaps.is_empty() {
        *acc_heaps = c_heaps;
    } else if !c_heaps.is_empty()
        && !accumulate_constraint_permitted_heaps(ctx, acc_heaps, &c_heaps)
    {
        return false;
    }

    true
}

fn accumulate_constraint_image_formats(
    ctx: &dyn ConstraintsContext,
    acc: &mut Vec<fsysmem2::ImageFormatConstraints>,
    mut c: Vec<fsysmem2::ImageFormatConstraints>,
) -> bool {
    debug_assert!(!acc.is_empty());

    if !replicate_any_pixel_format_and_modifier_do_not_cares(&c, acc)
        || !replicate_any_pixel_format_and_modifier_do_not_cares(acc, &mut c)
    {
        ctx.log_error("ReplicateAnyPixelFormatAndModifierDoNotCares failed");
        return false;
    }

    let mut ai = 0;
    while ai < acc.len() {
        let acc_pfm = sanitized_pixel_format_and_modifier(&acc[ai]);
        let mut is_found_in_c = false;
        for ci in 0..c.len() {
            let c_pfm = sanitized_pixel_format_and_modifier(&c[ci]);
            if acc_pfm == c_pfm {
                let c_entry = c.swap_remove(ci);
                if accumulate_constraint_image_format(ctx, &mut acc[ai], c_entry) {
                    is_found_in_c = true;
                }
                break;
            }
        }
        if !is_found_in_c {
            acc.swap_remove(ai);
            continue;
        }
        ai += 1;
    }

    if acc.is_empty() {
        // Safe to check under `accumulate_*` because a single participant is permitted to specify
        // zero `image_format_constraints`; we only fail when a non-zero list drops to zero
        // (checked here), or when no participant implies a non-zero buffer size (checked in
        // `combine_constraints` / `generate_unpopulated_buffer_collection_info`).
        ctx.log_warn("all pixel_format(s) eliminated");
        return false;
    }
    true
}

fn accumulate_constraint_image_format(
    ctx: &dyn ConstraintsContext,
    acc: &mut fsysmem2::ImageFormatConstraints,
    c: fsysmem2::ImageFormatConstraints,
) -> bool {
    debug_assert_eq!(
        sanitized_pixel_format_and_modifier(acc),
        sanitized_pixel_format_and_modifier(&c)
    );

    if !accumulate_constraint_color_spaces(
        ctx,
        acc.color_spaces.as_mut().unwrap(),
        c.color_spaces.unwrap(),
    ) {
        return false;
    }

    {
        let a_min = acc.min_size.as_mut().unwrap();
        let c_min = c.min_size.unwrap();
        a_min.width = a_min.width.max(c_min.width);
        a_min.height = a_min.height.max(c_min.height);
    }
    {
        let a_max = acc.max_size.as_mut().unwrap();
        let c_max = c.max_size.unwrap();
        a_max.width = a_max.width.min(c_max.width);
        a_max.height = a_max.height.min(c_max.height);
    }
    acc.min_bytes_per_row = Some(acc.min_bytes_per_row.unwrap().max(c.min_bytes_per_row.unwrap()));
    acc.max_bytes_per_row = Some(acc.max_bytes_per_row.unwrap().min(c.max_bytes_per_row.unwrap()));
    acc.max_width_times_height =
        Some(acc.max_width_times_height.unwrap().min(c.max_width_times_height.unwrap()));

    {
        let a_sa = acc.size_alignment.as_mut().unwrap();
        let c_sa = c.size_alignment.unwrap();
        a_sa.width = a_sa.width.max(c_sa.width);
        a_sa.height = a_sa.height.max(c_sa.height);
    }

    let Some(lcm) =
        checked_lcm_u32(acc.bytes_per_row_divisor.unwrap(), c.bytes_per_row_divisor.unwrap())
    else {
        ctx.log_error("!combine_bytes_per_row_divisor_result.is_ok()");
        return false;
    };
    acc.bytes_per_row_divisor = Some(lcm);
    acc.require_bytes_per_row_at_pixel_boundary = Some(
        acc.require_bytes_per_row_at_pixel_boundary.unwrap()
            || c.require_bytes_per_row_at_pixel_boundary.unwrap(),
    );
    acc.start_offset_divisor =
        Some(acc.start_offset_divisor.unwrap().max(c.start_offset_divisor.unwrap()));

    {
        let a_da = acc.display_rect_alignment.as_mut().unwrap();
        let c_da = c.display_rect_alignment.unwrap();
        a_da.width = a_da.width.max(c_da.width);
        a_da.height = a_da.height.max(c_da.height);
    }

    // The `required_*` space is accumulated by taking the union, and must fit fully within the
    // non-`required_*` intersection (else fail). For example, this lets a video decoder declare a
    // wide range of supported output dimensions while specifying exact current dimensions that are
    // presently required (`min == max`) for decode to proceed.
    {
        let a_rmin = acc.required_min_size.as_mut().unwrap();
        let c_rmin = c.required_min_size.unwrap();
        a_rmin.width = a_rmin.width.min(c_rmin.width);
        a_rmin.height = a_rmin.height.min(c_rmin.height);
    }
    {
        let a_rmax = acc.required_max_size.as_mut().unwrap();
        let c_rmax = c.required_max_size.unwrap();
        a_rmax.width = a_rmax.width.max(c_rmax.width);
        a_rmax.height = a_rmax.height.max(c_rmax.height);
    }
    acc.required_max_size_list.as_mut().unwrap().extend(c.required_max_size_list.unwrap());

    if let Some(c_alpha) = c.is_alpha_present {
        match acc.is_alpha_present {
            None => acc.is_alpha_present = Some(c_alpha),
            Some(a_alpha) if a_alpha != c_alpha => {
                ctx.log_info("*acc->is_alpha_present() != *c.is_alpha_present()");
                return false;
            }
            Some(_) => {}
        }
    }

    {
        let a_pad = acc.pad_for_block_size.as_mut().unwrap();
        let c_pad = c.pad_for_block_size.unwrap();
        a_pad.width = a_pad.width.max(c_pad.width);
        a_pad.height = a_pad.height.max(c_pad.height);
    }
    // `check_sanitize_image_format_constraints` already aligned each participant's
    // `bytes_per_row_divisor` to `stride_bytes_per_width_pixel * pad_for_block_size.width` (and
    // rejected `DoNotCare` / non-`Linear` formats when `pad_for_block_size > {1, 1}`), and block
    // widths are powers of 2 so `pad_block.width` equals their LCM; therefore the accumulated LCM
    // divisor is already a multiple of `block_width_in_bytes`.
    #[cfg(debug_assertions)]
    {
        let pad_block = acc.pad_for_block_size.unwrap();
        if pad_block.width > 1 || pad_block.height > 1 {
            let pfm = sanitized_pixel_format_and_modifier(acc);
            let stride_bytes_per_width_pixel =
                image_format::stride_bytes_per_width_pixel(&pfm).expect("supported format");
            let block_width_in_bytes = stride_bytes_per_width_pixel
                .checked_mul(pad_block.width)
                .expect("validated during NotAggregated sanitization");
            debug_assert_eq!(acc.bytes_per_row_divisor.unwrap() % block_width_in_bytes, 0);
        }
    }

    acc.pad_beyond_image_size_bytes =
        Some(acc.pad_beyond_image_size_bytes.unwrap().max(c.pad_beyond_image_size_bytes.unwrap()));

    true
}

fn accumulate_constraint_color_spaces(
    ctx: &dyn ConstraintsContext,
    acc: &mut Vec<fimages2::ColorSpace>,
    mut c: Vec<fimages2::ColorSpace>,
) -> bool {
    let acc_dnc = is_color_space_array_do_not_care(acc).expect("acc color_spaces valid");
    let c_dnc = is_color_space_array_do_not_care(&c).expect("c color_spaces valid");
    if acc_dnc && !c_dnc {
        replicate_color_space_do_not_care(&c, acc);
    } else if !acc_dnc && c_dnc {
        replicate_color_space_do_not_care(acc, &mut c);
    } else {
        debug_assert_eq!(acc_dnc, c_dnc);
    }

    let mut ai = 0;
    while ai < acc.len() {
        if c.contains(&acc[ai]) {
            ai += 1;
        } else {
            acc.swap_remove(ai);
        }
    }
    if acc.is_empty() {
        // Safe to check under `accumulate_*` because empty `color_spaces` is also rejected in
        // `check_sanitize_image_format_constraints`; early-outing here gives a clearer error.
        ctx.log_error("Zero color_space overlap");
        return false;
    }
    true
}

/// Selects a permitted heap for `constraints`.
///
/// When `secure_required` is false, registered secure heaps are never selected (even if
/// permitted), so the selected heap is always consistent with `BufferMemorySettings.is_secure`.
pub fn get_heap(
    ctx: &dyn ConstraintsContext,
    constraints: &fsysmem2::BufferMemoryConstraints,
) -> Result<fsysmem2::Heap, zx::Status> {
    if constraints.secure_required.unwrap() {
        // If multiple secure heaps are mutually permitted among all participants (rare outside of
        // tests), break ties deterministically by picking the alphabetically lowest `heap_type`
        // bind string. (Priority overrides via sysmem config can be added later if needed.)
        debug_assert!(is_secure_permitted(ctx, constraints));
        let mut best_heap: Option<fsysmem2::Heap> = None;
        ctx.foreach_secure_heap(&mut |secure_heap| {
            if !is_permitted_heap(constraints, secure_heap) {
                return true;
            }
            let replace = match &best_heap {
                None => true,
                Some(best) => secure_heap.heap_type.as_deref() < best.heap_type.as_deref(),
            };
            if replace {
                best_heap = Some(secure_heap.clone());
            }
            true
        });
        return Ok(best_heap.expect("is_secure_permitted guaranteed a secure heap"));
    }

    let system_ram = sysmem_version::make_heap(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0);
    if is_permitted_heap(constraints, &system_ram) {
        return Ok(system_ram);
    }

    for heap in constraints.permitted_heaps.as_deref().unwrap_or(&[]) {
        // `!secure_required`: a secure heap's buffers are HW-protected, so selecting one here
        // would produce `is_secure == false` settings on a secure heap.
        if is_secure_heap(ctx, heap) {
            continue;
        }
        let Some(cds) = ctx.get_heap_coherency_domain_support(heap) else {
            continue;
        };
        let cpu_match =
            cds.cpu_supported.unwrap_or(false) && constraints.cpu_domain_supported.unwrap();
        let ram_match =
            cds.ram_supported.unwrap_or(false) && constraints.ram_domain_supported.unwrap();
        let inacc_match = cds.inaccessible_supported.unwrap_or(false)
            && constraints.inaccessible_domain_supported.unwrap();
        if cpu_match || ram_match || inacc_match {
            return Ok(heap.clone());
        }
    }
    Err(zx::Status::NOT_FOUND)
}

/// Selects the coherency domain given aggregated `constraints`, `buffer_settings`,
/// `eager_commit_non_cpu_gfx`, and the chosen `allocator`.
pub fn get_coherency_domain(
    constraints: &fsysmem2::BufferCollectionConstraints,
    buffer_settings: &fsysmem2::BufferMemorySettings,
    eager_commit_non_cpu_gfx: bool,
    allocator: &dyn MemoryAllocator,
) -> Option<fsysmem2::CoherencyDomain> {
    let bmc = constraints.buffer_memory_constraints.as_ref().expect("bmc present");
    let cds = allocator
        .heap_properties()
        .coherency_domain_support
        .as_ref()
        .expect("coherency_domain_support present");

    let is_non_contiguous_system_ram = crate::utils::is_non_contiguous_system_ram(buffer_settings);

    // Display controllers generally aren't cache coherent, and when `eager_commit_non_cpu_gfx`
    // is enabled, non-contiguous System RAM (`heap.id == 0`) non-CPU Vulkan collections use
    // `WriteCombining` (when supported by Zircon), so prefer RAM coherency domain when supported.
    //
    // TODO(https://fxbug.dev/587282662): Base on the system in use.
    let prefer_ram = constraints.usage.as_ref().is_some_and(|u| {
        u.display.unwrap_or(0) != 0
            || (eager_commit_non_cpu_gfx
                && is_non_contiguous_system_ram
                && u.cpu.unwrap_or(0) == 0
                && u.vulkan.unwrap_or(0) != 0)
    });
    if prefer_ram && cds.ram_supported.unwrap_or(false) && bmc.ram_domain_supported.unwrap() {
        return Some(fsysmem2::CoherencyDomain::Ram);
    }
    if cds.cpu_supported.unwrap_or(false) && bmc.cpu_domain_supported.unwrap() {
        return Some(fsysmem2::CoherencyDomain::Cpu);
    }
    if cds.ram_supported.unwrap_or(false) && bmc.ram_domain_supported.unwrap() {
        return Some(fsysmem2::CoherencyDomain::Ram);
    }
    if cds.inaccessible_supported.unwrap_or(false) && bmc.inaccessible_domain_supported.unwrap() {
        // Intentionally permit treating as `Inaccessible` if we reach here, even if the heap
        // supports CPU access: the only domain in common among participants is `Inaccessible`.
        return Some(fsysmem2::CoherencyDomain::Inaccessible);
    }
    None
}

/// Deterministic tie-breaker when `UsagePixelFormatCost` costs compare equal.
//
// TODO(https://fxbug.dev/587282662): Pay attention to `constraints.usage`, by checking any
// overrides that prefer particular `PixelFormat` based on a usage / usage combination.
pub fn compare_image_format_constraints_tie_breaker(
    a: &fsysmem2::ImageFormatConstraints,
    b: &fsysmem2::ImageFormatConstraints,
) -> std::cmp::Ordering {
    a.pixel_format
        .unwrap()
        .into_primitive()
        .cmp(&b.pixel_format.unwrap().into_primitive())
        .then_with(|| a.pixel_format_modifier.is_some().cmp(&b.pixel_format_modifier.is_some()))
        .then_with(|| match (a.pixel_format_modifier, b.pixel_format_modifier) {
            (Some(am), Some(bm)) => am.into_primitive().cmp(&bm.into_primitive()),
            _ => std::cmp::Ordering::Equal,
        })
}

/// Logs `ImageFormatConstraints` at the current indent depth (used under verbose logging and on
/// `pad_for_block_size` failure).
pub fn log_image_format_constraints(
    ctx: &dyn ConstraintsContext,
    indent: IndentTracker,
    node_id: Option<NodeId>,
    ifc: &fsysmem2::ImageFormatConstraints,
) {
    let indent = indent.nested(1);

    if let Some(pf) = ifc.pixel_format {
        ctx.log_client_info(
            node_id,
            &format!("{indent}*ifc.pixel_format(): {}", pf.into_primitive()),
        );
    }
    if let Some(pm) = ifc.pixel_format_modifier {
        ctx.log_client_info(
            node_id,
            &format!("{indent}*ifc.pixel_format_modifier(): {:#x}", pm.into_primitive()),
        );
    }
    if let Some(pfms) = &ifc.pixel_format_and_modifiers {
        ctx.log_client_info(
            node_id,
            &format!("{indent}pixel_format_and_modifiers.size(): {}", pfms.len()),
        );
        let sub_indent = indent.nested(1);
        for pfm in pfms {
            ctx.log_client_info(
                node_id,
                &format!("{sub_indent}pixel_format(): {}", pfm.pixel_format.into_primitive()),
            );
            ctx.log_client_info(
                node_id,
                &format!(
                    "{sub_indent}pixel_format_modifier(): {:#x}",
                    pfm.pixel_format_modifier.into_primitive()
                ),
            );
        }
    }
    if let Some(s) = ifc.min_size {
        ctx.log_client_info(node_id, &format!("{indent}ifc.min_size()->width(): {}", s.width));
        ctx.log_client_info(node_id, &format!("{indent}ifc.min_size()->height(): {}", s.height));
    }
    if let Some(s) = ifc.max_size {
        ctx.log_client_info(node_id, &format!("{indent}ifc.max_size()->width(): {}", s.width));
        ctx.log_client_info(node_id, &format!("{indent}ifc.max_size()->height(): {}", s.height));
    }
    if let Some(v) = ifc.min_bytes_per_row {
        ctx.log_client_info(node_id, &format!("{indent}*ifc.min_bytes_per_row(): {v}"));
    }
    if let Some(v) = ifc.max_bytes_per_row {
        ctx.log_client_info(node_id, &format!("{indent}*ifc.max_bytes_per_row(): {v}"));
    }
    if let Some(v) = ifc.max_width_times_height {
        ctx.log_client_info(node_id, &format!("{indent}*ifc.max_width_times_height(): {v:#x}"));
    }
    if let Some(s) = ifc.size_alignment {
        ctx.log_client_info(
            node_id,
            &format!("{indent}ifc.size_alignment()->width(): {}", s.width),
        );
        ctx.log_client_info(
            node_id,
            &format!("{indent}ifc.size_alignment()->height(): {}", s.height),
        );
    }
    if let Some(s) = ifc.display_rect_alignment {
        ctx.log_client_info(
            node_id,
            &format!("{indent}ifc.display_rect_alignment()->width(): {}", s.width),
        );
        ctx.log_client_info(
            node_id,
            &format!("{indent}ifc.display_rect_alignment()->height(): {}", s.height),
        );
    }
    if let Some(s) = ifc.required_min_size {
        ctx.log_client_info(
            node_id,
            &format!("{indent}ifc.required_min_size()->width(): {}", s.width),
        );
        ctx.log_client_info(
            node_id,
            &format!("{indent}ifc.required_min_size()->height(): {}", s.height),
        );
    }
    if let Some(s) = ifc.required_max_size {
        ctx.log_client_info(
            node_id,
            &format!("{indent}ifc.required_max_size()->width(): {}", s.width),
        );
        ctx.log_client_info(
            node_id,
            &format!("{indent}ifc.required_max_size()->height(): {}", s.height),
        );
    }
    if let Some(list) = &ifc.required_max_size_list {
        ctx.log_client_info(
            node_id,
            &format!("{indent}required_max_size_list.size(): {}", list.len()),
        );
        let sub_indent = indent.nested(1);
        for (i, s) in list.iter().enumerate() {
            ctx.log_client_info(
                node_id,
                &format!("{sub_indent}required_max_size_list[{i}]: {{{}, {}}}", s.width, s.height),
            );
        }
    }
    if let Some(v) = ifc.bytes_per_row_divisor {
        ctx.log_client_info(node_id, &format!("{indent}*ifc.bytes_per_row_divisor(): {v}"));
    }
    if let Some(v) = ifc.start_offset_divisor {
        ctx.log_client_info(node_id, &format!("{indent}*ifc.start_offset_divisor(): {v}"));
    }
}

/// Logs `BufferCollectionConstraints` for verbose debugging.
pub fn log_constraints(
    ctx: &dyn ConstraintsContext,
    node_id: Option<NodeId>,
    constraints: &fsysmem2::BufferCollectionConstraints,
) {
    debug_assert!(ctx.is_verbose_logging());
    let indent_root = IndentTracker::new(0);
    if let Some(nid) = node_id {
        ctx.log_info(&format!("Constraints - NodeId: {nid:?}"));
    } else {
        ctx.log_info("Constraints (aggregated / previously chosen):");
    }

    let indent = indent_root.nested(1);
    if let Some(usage) = &constraints.usage {
        if let Some(v) = usage.none {
            ctx.log_client_info(node_id, &format!("{indent}*usage.none(): {v:#x}"));
        }
        if let Some(v) = usage.cpu {
            ctx.log_client_info(node_id, &format!("{indent}*usage.cpu(): {v:#x}"));
        }
        if let Some(v) = usage.vulkan {
            ctx.log_client_info(node_id, &format!("{indent}*usage.vulkan(): {v:#x}"));
        }
        if let Some(v) = usage.display {
            ctx.log_client_info(node_id, &format!("{indent}*usage.display(): {v:#x}"));
        }
        if let Some(v) = usage.video {
            ctx.log_client_info(node_id, &format!("{indent}*usage.video(): {v:#x}"));
        }
    }
    if let Some(v) = constraints.min_buffer_count {
        ctx.log_client_info(node_id, &format!("{indent}*c.min_buffer_count(): {v}"));
    }
    if let Some(v) = constraints.max_buffer_count {
        ctx.log_client_info(node_id, &format!("{indent}*c.max_buffer_count(): {v}"));
    }
    if let Some(v) = constraints.min_buffer_count_for_camping {
        ctx.log_client_info(node_id, &format!("{indent}*c.min_buffer_count_for_camping(): {v}"));
    }
    if let Some(v) = constraints.min_buffer_count_for_dedicated_slack {
        ctx.log_client_info(
            node_id,
            &format!("{indent}*c.min_buffer_count_for_dedicated_slack(): {v}"),
        );
    }
    if let Some(v) = constraints.min_buffer_count_for_shared_slack {
        ctx.log_client_info(
            node_id,
            &format!("{indent}*c.min_buffer_count_for_shared_slack(): {v}"),
        );
    }
    if let Some(bmc) = &constraints.buffer_memory_constraints {
        ctx.log_info(&format!("{indent}c.buffer_memory_constraints():"));
        let sub_indent = indent.nested(1);
        if let Some(v) = bmc.min_size_bytes {
            ctx.log_client_info(node_id, &format!("{sub_indent}*bmc.min_size_bytes(): {v:#x}"));
        }
        if let Some(v) = bmc.max_size_bytes {
            ctx.log_client_info(node_id, &format!("{sub_indent}*bmc.max_size_bytes(): {v:#x}"));
        }
        if let Some(v) = bmc.physically_contiguous_required {
            ctx.log_client_info(
                node_id,
                &format!("{sub_indent}*bmc.physically_contiguous_required(): {}", u8::from(v)),
            );
        }
        if let Some(v) = bmc.secure_required {
            ctx.log_client_info(
                node_id,
                &format!("{sub_indent}*bmc.secure_required(): {}", u8::from(v)),
            );
        }
        if let Some(v) = bmc.cpu_domain_supported {
            ctx.log_client_info(
                node_id,
                &format!("{sub_indent}*bmc.cpu_domain_supported(): {}", u8::from(v)),
            );
        }
        if let Some(v) = bmc.ram_domain_supported {
            ctx.log_client_info(
                node_id,
                &format!("{sub_indent}*bmc.ram_domain_supported(): {}", u8::from(v)),
            );
        }
        if let Some(v) = bmc.inaccessible_domain_supported {
            ctx.log_client_info(
                node_id,
                &format!("{sub_indent}*bmc.inaccessible_domain_supported(): {}", u8::from(v)),
            );
        }
        if let Some(heaps) = &bmc.permitted_heaps {
            ctx.log_info(&format!("{sub_indent}permitted_heaps.size() {}", heaps.len()));
            for (i, heap) in heaps.iter().enumerate() {
                ctx.log_info(&format!(
                    "{sub_indent}  permitted_heaps[{i}]: type={:?} id={:?}",
                    heap.heap_type, heap.id
                ));
            }
        }
    } else {
        ctx.log_info(&format!("{indent}!c.buffer_memory_constraints().has_value()"));
    }

    let ifcs = constraints.image_format_constraints.as_deref().unwrap_or(&[]);
    ctx.log_info(&format!("{indent}image_format_constraints.count() {}", ifcs.len()));
    for (i, ifc) in ifcs.iter().enumerate() {
        ctx.log_info(&format!("{indent}  image_format_constraints[{i}] (ifc):"));
        log_image_format_constraints(ctx, indent.nested(1), node_id, ifc);
    }
}

/// Logs `BufferCollectionInfo` for verbose debugging.
pub fn log_buffer_collection_info(
    ctx: &dyn ConstraintsContext,
    indent: IndentTracker,
    bci: &fsysmem2::BufferCollectionInfo,
) {
    debug_assert!(ctx.is_verbose_logging());
    let indent = indent.nested(1);
    if let Some(id) = bci.buffer_collection_id {
        ctx.log_client_info(None, &format!("{indent}*bci.buffer_collection_id(): {id:#x}"));
    }
    ctx.log_info(&format!("{indent}settings:"));
    if let Some(sbs) = &bci.settings {
        let sub_indent = indent.nested(1);
        if let Some(bms) = &sbs.buffer_settings {
            ctx.log_info(&format!("{sub_indent}buffer_settings:"));
            if let Some(v) = bms.size_bytes {
                ctx.log_client_info(None, &format!("{sub_indent}  *bms.size_bytes(): {v:#x}"));
            }
            if let Some(v) = bms.raw_vmo_size {
                ctx.log_client_info(None, &format!("{sub_indent}  *bms.raw_vmo_size(): {v:#x}"));
            }
            if let Some(v) = bms.is_physically_contiguous {
                ctx.log_client_info(
                    None,
                    &format!("{sub_indent}  *bms.is_physically_contiguous(): {}", u8::from(v)),
                );
            }
            if let Some(v) = bms.is_secure {
                ctx.log_client_info(
                    None,
                    &format!("{sub_indent}  *bms.is_secure(): {}", u8::from(v)),
                );
            }
            if let Some(v) = bms.coherency_domain {
                ctx.log_info(&format!("{sub_indent}  coherency_domain: {}", v.into_primitive()));
            }
            if let Some(h) = &bms.heap {
                ctx.log_info(&format!("{sub_indent}  heap: type={:?} id={:?}", h.heap_type, h.id));
            }
        }
        if let Some(ifc) = &sbs.image_format_constraints {
            ctx.log_info(&format!("{sub_indent}image_format_constraints:"));
            log_image_format_constraints(ctx, sub_indent, None, ifc);
        }
    }
    if let Some(bufs) = &bci.buffers {
        ctx.log_info(&format!("{indent}buffers.size(): {}", bufs.len()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_allocator::build_heap_properties_with_coherency_domain_support;

    struct TestConstraintsCtx {
        ram_props: fhw_sysmem::HeapProperties,
        secure_heaps: Vec<fsysmem2::Heap>,
        errors: std::cell::RefCell<Vec<String>>,
    }

    impl TestConstraintsCtx {
        fn new() -> Self {
            Self {
                ram_props: build_heap_properties_with_coherency_domain_support(
                    /*cpu_supported=*/ true, /*ram_supported=*/ true,
                    /*inaccessible_supported=*/ true, /*need_clear=*/ false,
                    /*need_flush=*/ false,
                ),
                secure_heaps: Vec::new(),
                errors: std::cell::RefCell::new(Vec::new()),
            }
        }

        fn take_errors(&self) -> Vec<String> {
            std::mem::take(&mut *self.errors.borrow_mut())
        }
    }

    impl ConstraintsContext for TestConstraintsCtx {
        fn is_secure_mem_ready(&self) -> bool {
            true
        }
        fn should_log_info(&self) -> bool {
            false
        }
        fn foreach_secure_heap(&self, f: &mut dyn FnMut(&fsysmem2::Heap) -> bool) {
            for heap in &self.secure_heaps {
                if !f(heap) {
                    break;
                }
            }
        }
        fn get_heap_coherency_domain_support(
            &self,
            heap: &fsysmem2::Heap,
        ) -> Option<fhw_sysmem::CoherencyDomainSupport> {
            if heap.heap_type.as_deref() == Some(sysmem_heap::HEAP_TYPE_SYSTEM_RAM) {
                self.ram_props.coherency_domain_support.clone()
            } else {
                None
            }
        }
        fn is_verbose_logging(&self) -> bool {
            false
        }
        fn set_current_node(&mut self, _node_id: Option<NodeId>) {}
        fn log_info(&self, _msg: &str) {}
        fn log_warn(&self, _msg: &str) {}
        fn log_error(&self, msg: &str) {
            self.errors.borrow_mut().push(msg.to_string());
        }
        fn log_client_info(&self, _node_id: Option<NodeId>, _msg: &str) {}
    }

    struct StubAllocator {
        props: fhw_sysmem::HeapProperties,
    }

    impl MemoryAllocator for StubAllocator {
        fn allocate(
            &mut self,
            _raw_vmo_size: u64,
            _min_physical_alignment: Option<u64>,
            _settings: &fsysmem2::SingleBufferSettings,
            _name: Option<&str>,
            _buffer_collection_id: u64,
            _buffer_index: u32,
        ) -> Result<zx::Vmo, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }
        fn delete(&mut self, _parent_vmo: zx::Vmo) {}
        fn heap_properties(&self) -> &fhw_sysmem::HeapProperties {
            &self.props
        }
        fn add_destroy_callback(&mut self, _key: u64, _callback: Box<dyn FnOnce()>) {}
        fn remove_destroy_callback(&mut self, _key: u64) {}
        fn is_empty(&self) -> bool {
            true
        }
        fn id(&self) -> u64 {
            0
        }
    }

    #[fuchsia::test]
    fn combine_constraints_empty_list_returns_none() {
        let mut ctx = TestConstraintsCtx::new();
        assert_eq!(combine_constraints(&mut ctx, vec![]), None);
    }

    #[fuchsia::test]
    fn display_coherency_domain_shortcut_requires_heap_ram_support() {
        let alloc = StubAllocator {
            props: build_heap_properties_with_coherency_domain_support(
                /*cpu_supported=*/ true, /*ram_supported=*/ false,
                /*inaccessible_supported=*/ false, /*need_clear=*/ false,
                /*need_flush=*/ false,
            ),
        };
        let constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
                ..Default::default()
            }),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                cpu_domain_supported: Some(true),
                ram_domain_supported: Some(true),
                inaccessible_domain_supported: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        let system_ram_settings = fsysmem2::BufferMemorySettings {
            is_physically_contiguous: Some(false),
            heap: Some(sysmem_version::make_heap(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0)),
            ..Default::default()
        };
        assert_eq!(
            get_coherency_domain(
                &constraints,
                &system_ram_settings,
                /*eager_commit_non_cpu_gfx=*/ true,
                &alloc,
            ),
            Some(fsysmem2::CoherencyDomain::Cpu)
        );
    }

    #[fuchsia::test]
    fn get_coherency_domain_vulkan_ram_preference_scope_and_config() {
        let dual_domain_alloc = StubAllocator {
            props: build_heap_properties_with_coherency_domain_support(
                /*cpu_supported=*/ true, /*ram_supported=*/ true,
                /*inaccessible_supported=*/ false, /*need_clear=*/ false,
                /*need_flush=*/ false,
            ),
        };
        let make_constraints =
            |usage: fsysmem2::BufferUsage| fsysmem2::BufferCollectionConstraints {
                usage: Some(usage),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    cpu_domain_supported: Some(true),
                    ram_domain_supported: Some(true),
                    inaccessible_domain_supported: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            };
        let non_contig_sysram = fsysmem2::BufferMemorySettings {
            is_physically_contiguous: Some(false),
            heap: Some(sysmem_version::make_heap(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0)),
            ..Default::default()
        };
        let contig_sysram = fsysmem2::BufferMemorySettings {
            is_physically_contiguous: Some(true),
            heap: Some(sysmem_version::make_heap(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0)),
            ..Default::default()
        };
        let external_heap = fsysmem2::BufferMemorySettings {
            is_physically_contiguous: Some(false),
            heap: Some(sysmem_version::make_heap("fuchsia.goldfish.HostVisible", 0)),
            ..Default::default()
        };

        let non_cpu_vulkan = make_constraints(fsysmem2::BufferUsage {
            vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
            ..Default::default()
        });
        // Non-contiguous System RAM (id == 0) + config enabled -> Ram.
        assert_eq!(
            get_coherency_domain(&non_cpu_vulkan, &non_contig_sysram, true, &dual_domain_alloc),
            Some(fsysmem2::CoherencyDomain::Ram)
        );
        // Same constraints with config disabled -> Cpu.
        assert_eq!(
            get_coherency_domain(&non_cpu_vulkan, &non_contig_sysram, false, &dual_domain_alloc),
            Some(fsysmem2::CoherencyDomain::Cpu)
        );
        // Physically contiguous System RAM -> Cpu even when config enabled.
        assert_eq!(
            get_coherency_domain(&non_cpu_vulkan, &contig_sysram, true, &dual_domain_alloc),
            Some(fsysmem2::CoherencyDomain::Cpu)
        );
        // External dual-domain heap (e.g. goldfish HostVisible) -> Cpu even when config enabled.
        assert_eq!(
            get_coherency_domain(&non_cpu_vulkan, &external_heap, true, &dual_domain_alloc),
            Some(fsysmem2::CoherencyDomain::Cpu)
        );

        // CPU + Vulkan (display == 0) with both domains supported -> Cpu even when config enabled.
        let cpu_and_vulkan = make_constraints(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN),
            vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
            ..Default::default()
        });
        assert_eq!(
            get_coherency_domain(&cpu_and_vulkan, &non_contig_sysram, true, &dual_domain_alloc),
            Some(fsysmem2::CoherencyDomain::Cpu)
        );
    }

    #[fuchsia::test]
    fn get_heap_skips_secure_heaps_when_secure_required_is_false() {
        struct SecureTestCtx {
            secure_heap: fsysmem2::Heap,
            non_secure_heap: fsysmem2::Heap,
            inacc_props: fhw_sysmem::HeapProperties,
        }

        impl ConstraintsContext for SecureTestCtx {
            fn is_secure_mem_ready(&self) -> bool {
                true
            }
            fn should_log_info(&self) -> bool {
                false
            }
            fn foreach_secure_heap(&self, f: &mut dyn FnMut(&fsysmem2::Heap) -> bool) {
                let _ = f(&self.secure_heap);
            }
            fn get_heap_coherency_domain_support(
                &self,
                heap: &fsysmem2::Heap,
            ) -> Option<fhw_sysmem::CoherencyDomainSupport> {
                if heap == &self.secure_heap || heap == &self.non_secure_heap {
                    self.inacc_props.coherency_domain_support.clone()
                } else {
                    None
                }
            }
            fn is_verbose_logging(&self) -> bool {
                false
            }
            fn set_current_node(&mut self, _node_id: Option<NodeId>) {}
            fn log_info(&self, _msg: &str) {}
            fn log_warn(&self, _msg: &str) {}
            fn log_error(&self, _msg: &str) {}
            fn log_client_info(&self, _node_id: Option<NodeId>, _msg: &str) {}
        }

        let secure_heap = sysmem_version::make_heap("test.secure", 0);
        let non_secure_heap = sysmem_version::make_heap("test.non_secure", 0);
        let ctx = SecureTestCtx {
            secure_heap: secure_heap.clone(),
            non_secure_heap: non_secure_heap.clone(),
            inacc_props: build_heap_properties_with_coherency_domain_support(
                /*cpu_supported=*/ false, /*ram_supported=*/ false,
                /*inaccessible_supported=*/ true, /*need_clear=*/ true,
                /*need_flush=*/ false,
            ),
        };

        // Only a secure heap permitted while `secure_required == false` must not select it.
        let only_secure_bmc = fsysmem2::BufferMemoryConstraints {
            secure_required: Some(false),
            cpu_domain_supported: Some(false),
            ram_domain_supported: Some(false),
            inaccessible_domain_supported: Some(true),
            permitted_heaps: Some(vec![secure_heap.clone()]),
            ..Default::default()
        };
        assert_eq!(get_heap(&ctx, &only_secure_bmc), Err(zx::Status::NOT_FOUND));

        // When a non-secure heap is also listed after the secure heap, skip the secure heap and
        // select the non-secure heap.
        let mixed_bmc = fsysmem2::BufferMemoryConstraints {
            permitted_heaps: Some(vec![secure_heap.clone(), non_secure_heap.clone()]),
            ..only_secure_bmc.clone()
        };
        assert_eq!(get_heap(&ctx, &mixed_bmc), Ok(non_secure_heap));

        // With `secure_required == true`, the secure heap is selected as expected.
        let secure_req_bmc =
            fsysmem2::BufferMemoryConstraints { secure_required: Some(true), ..only_secure_bmc };
        assert_eq!(get_heap(&ctx, &secure_req_bmc), Ok(secure_heap));
    }

    #[fuchsia::test]
    fn required_max_size_list_dedup_is_canonical_and_idempotent() {
        let mut ctx = TestConstraintsCtx::new();
        let make_entry = |sizes: Vec<fmath::SizeU>| ConstraintsEntry {
            constraints: fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                min_buffer_count: Some(1),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    required_max_size_list: Some(sizes),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            must_match_settings: None,
            node_id: None,
        };
        let first = combine_constraints(
            &mut ctx,
            vec![make_entry(vec![
                fmath::SizeU { width: 200, height: 100 },
                fmath::SizeU { width: 50, height: 50 }, // dominated by both; should be pruned
                fmath::SizeU { width: 100, height: 200 },
            ])],
        )
        .expect("first combine");
        let first_list = first.image_format_constraints.as_ref().unwrap()[0]
            .required_max_size_list
            .as_ref()
            .unwrap()
            .clone();
        assert_eq!(
            first_list,
            vec![
                fmath::SizeU { width: 100, height: 200 },
                fmath::SizeU { width: 200, height: 100 },
            ]
        );

        // Re-combining with a reordered list or subset in front (e.g. during `AttachToken`,
        // `GetVmoInfo`, or `must_match_vmo`) must yield the exact same canonical order.
        let second = combine_constraints(
            &mut ctx,
            vec![
                make_entry(vec![fmath::SizeU { width: 200, height: 100 }]),
                make_entry(first_list.clone()),
            ],
        )
        .expect("second combine");
        let second_list = second.image_format_constraints.as_ref().unwrap()[0]
            .required_max_size_list
            .as_ref()
            .unwrap();
        assert_eq!(second_list, &first_list);

        // Re-combining the already-sorted list on its own, or with the first element in front,
        // exercises canonical sorting (without `sort_by_key`, back-to-front dedup reverses both).
        let third = combine_constraints(&mut ctx, vec![make_entry(first_list.clone())])
            .expect("third combine");
        let third_list = third.image_format_constraints.as_ref().unwrap()[0]
            .required_max_size_list
            .as_ref()
            .unwrap();
        assert_eq!(third_list, &first_list);

        let fourth = combine_constraints(
            &mut ctx,
            vec![
                make_entry(vec![fmath::SizeU { width: 100, height: 200 }]),
                make_entry(first_list.clone()),
            ],
        )
        .expect("fourth combine");
        let fourth_list = fourth.image_format_constraints.as_ref().unwrap()[0]
            .required_max_size_list
            .as_ref()
            .unwrap();
        assert_eq!(fourth_list, &first_list);
    }

    #[fuchsia::test]
    fn duplicate_and_combineable_format_check_matches_pairwise_oracle() {
        let ctx = TestConstraintsCtx::new();
        let make_ifc = |pf: fimages2::PixelFormat, pm: fimages2::PixelFormatModifier| {
            fsysmem2::ImageFormatConstraints {
                pixel_format: Some(pf),
                pixel_format_modifier: Some(pm),
                ..Default::default()
            }
        };

        // Direct cases verifying exact duplicate and wildcard-combineable rejection (never
        // silently deduplicating).
        let rgba = fimages2::PixelFormat::R8G8B8A8;
        let nv12 = fimages2::PixelFormat::Nv12;
        let pf_dnc = fimages2::PixelFormat::DoNotCare;
        let lin = fimages2::PixelFormatModifier::Linear;
        let afbc = fimages2::PixelFormatModifier::ArmAfbc16X16;
        let mod_dnc = fimages2::PixelFormatModifier::DoNotCare;

        // Exact duplicates -> rejected (including single-axis wildcards), both on the small-slice
        // fast path and above the `HashSet` threshold.
        let pad_mod = fimages2::PixelFormatModifier::IntelI915XTiled;
        let pad_concrete: Vec<_> = [
            fimages2::PixelFormat::R8G8B8X8,
            fimages2::PixelFormat::B8G8R8A8,
            fimages2::PixelFormat::B8G8R8X8,
            fimages2::PixelFormat::R5G6B5,
            fimages2::PixelFormat::R8,
            fimages2::PixelFormat::R8G8,
            fimages2::PixelFormat::L8,
            fimages2::PixelFormat::I420,
        ]
        .into_iter()
        .map(|pf| make_ifc(pf, pad_mod))
        .collect();

        for (pf, pm) in [(rgba, lin), (pf_dnc, mod_dnc), (rgba, mod_dnc), (pf_dnc, lin)] {
            ctx.take_errors();
            assert!(!check_no_duplicate_or_combineable_formats(
                &ctx,
                &[make_ifc(pf, pm), make_ifc(pf, pm)]
            ));
            let errors = ctx.take_errors();
            assert!(
                errors.iter().any(|e| e.contains("image formats are identical")),
                "expected identical-format error for ({pf:?}, {pm:?}), got {errors:?}"
            );

            let mut large = pad_concrete.clone();
            large.push(make_ifc(pf, pm));
            large.push(make_ifc(pf, pm));
            assert!(!check_no_duplicate_or_combineable_formats(&ctx, &large));
            let errors = ctx.take_errors();
            assert!(
                errors.iter().any(|e| e.contains("image formats are identical")),
                "expected identical-format error on HashSet path for ({pf:?}, {pm:?}), got {errors:?}"
            );
        }

        // `(DoNotCare, DoNotCare)` paired with concrete or partial wildcard -> rejected in both
        // orders.
        assert!(!check_no_duplicate_or_combineable_formats(
            &ctx,
            &[make_ifc(pf_dnc, mod_dnc), make_ifc(rgba, lin)]
        ));
        assert!(!check_no_duplicate_or_combineable_formats(
            &ctx,
            &[make_ifc(rgba, lin), make_ifc(pf_dnc, mod_dnc)]
        ));

        // Single-axis wildcard overlapping concrete -> rejected in both orders.
        assert!(!check_no_duplicate_or_combineable_formats(
            &ctx,
            &[make_ifc(rgba, mod_dnc), make_ifc(rgba, lin)]
        ));
        assert!(!check_no_duplicate_or_combineable_formats(
            &ctx,
            &[make_ifc(rgba, lin), make_ifc(rgba, mod_dnc)]
        ));
        assert!(!check_no_duplicate_or_combineable_formats(
            &ctx,
            &[make_ifc(pf_dnc, lin), make_ifc(rgba, lin)]
        ));
        assert!(!check_no_duplicate_or_combineable_formats(
            &ctx,
            &[make_ifc(rgba, lin), make_ifc(pf_dnc, lin)]
        ));

        // Cross-axis wildcards `(rgba, DoNotCare)` + `(DoNotCare, Linear)` -> rejected because
        // `(rgba, Linear)` is supported.
        assert!(!check_no_duplicate_or_combineable_formats(
            &ctx,
            &[make_ifc(rgba, mod_dnc), make_ifc(pf_dnc, lin)]
        ));
        assert!(!check_no_duplicate_or_combineable_formats(
            &ctx,
            &[make_ifc(pf_dnc, lin), make_ifc(rgba, mod_dnc)]
        ));

        // Disjoint concrete and disjoint same-axis wildcards -> accepted.
        assert!(check_no_duplicate_or_combineable_formats(
            &ctx,
            &[make_ifc(rgba, lin), make_ifc(nv12, lin), make_ifc(rgba, afbc)]
        ));
        assert!(check_no_duplicate_or_combineable_formats(
            &ctx,
            &[make_ifc(rgba, mod_dnc), make_ifc(nv12, mod_dnc)]
        ));
        assert!(check_no_duplicate_or_combineable_formats(
            &ctx,
            &[make_ifc(pf_dnc, lin), make_ifc(pf_dnc, afbc)]
        ));

        // Exhaustive subset oracle over a representative alphabet including concrete formats,
        // single-axis wildcards, `(DoNotCare, DoNotCare)`, and a format/modifier pair whose
        // cross-product `(Nv12, ArmAfbc16X16)` is unsupported by `image_format`.
        let alphabet = [
            (pf_dnc, mod_dnc),
            (rgba, mod_dnc),
            (nv12, mod_dnc),
            (pf_dnc, lin),
            (pf_dnc, afbc),
            (rgba, lin),
            (nv12, lin),
            (rgba, afbc),
        ];
        assert!(
            !image_format::is_supported(&fsysmem2::PixelFormatAndModifier {
                pixel_format: nv12,
                pixel_format_modifier: afbc,
            }),
            "test relies on (Nv12, ArmAfbc16X16) being unsupported to exercise cross-wildcard filtering"
        );
        let pairwise_oracle = |ifcs: &[fsysmem2::ImageFormatConstraints]| -> bool {
            for i in 0..ifcs.len() {
                let a = sanitized_pixel_format_and_modifier(&ifcs[i]);
                for j in (i + 1)..ifcs.len() {
                    let b = sanitized_pixel_format_and_modifier(&ifcs[j]);
                    if a == b || is_pixel_format_and_modifier_combineable(&a, &b) {
                        return false;
                    }
                }
            }
            true
        };
        for mask in 0u32..(1u32 << alphabet.len()) {
            let subset: Vec<_> = alphabet
                .iter()
                .enumerate()
                .filter(|&(bit, _)| (mask & (1 << bit)) != 0)
                .map(|(_, &(pf, pm))| make_ifc(pf, pm))
                .collect();
            assert_eq!(
                check_no_duplicate_or_combineable_formats(&ctx, &subset),
                pairwise_oracle(&subset),
                "mismatch for subset mask {mask:#x}"
            );

            // Also pad with 8 disjoint concrete formats (`len > 8`) so the `HashSet` path is
            // exhaustively verified against the pairwise oracle.
            let mut padded = pad_concrete.clone();
            padded.extend(subset);
            assert_eq!(
                check_no_duplicate_or_combineable_formats(&ctx, &padded),
                pairwise_oracle(&padded),
                "mismatch on HashSet path for subset mask {mask:#x}"
            );
        }
    }

    #[fuchsia::test]
    fn flatten_and_select_best_color_space() {
        let mut ctx = TestConstraintsCtx::new();
        let entry = ConstraintsEntry {
            constraints: fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_SAMPLED),
                    ..Default::default()
                }),
                min_buffer_count: Some(1),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    pixel_format_and_modifiers: Some(vec![fsysmem2::PixelFormatAndModifier {
                        pixel_format: fimages2::PixelFormat::B8G8R8A8,
                        pixel_format_modifier: fimages2::PixelFormatModifier::Linear,
                    }]),
                    min_size: Some(fmath::SizeU { width: 64, height: 64 }),
                    color_spaces: Some(vec![
                        fimages2::ColorSpace::Passthrough,
                        fimages2::ColorSpace::Srgb,
                    ]),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            must_match_settings: None,
            node_id: None,
        };
        let combined = combine_constraints(&mut ctx, vec![entry]).expect("combine ok");
        let ifcs = combined.image_format_constraints.as_ref().unwrap();
        assert_eq!(ifcs.len(), 2);
        for ifc in ifcs {
            // `Srgb` ranks higher than `Passthrough`.
            assert_eq!(ifc.color_spaces.as_deref(), Some(&[fimages2::ColorSpace::Srgb][..]));
        }
    }

    #[fuchsia::test]
    fn rejects_invalid_buffer_count_and_secure_cpu_usage() {
        let mut ctx = TestConstraintsCtx::new();

        // `min_buffer_count > max_buffer_count` rejected.
        let bad_counts = ConstraintsEntry {
            constraints: fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                min_buffer_count: Some(3),
                max_buffer_count: Some(2),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(4096),
                    ..Default::default()
                }),
                ..Default::default()
            },
            must_match_settings: None,
            node_id: None,
        };
        assert!(combine_constraints(&mut ctx, vec![bad_counts]).is_none());
        let count_errors = ctx.take_errors();
        assert!(
            count_errors.iter().any(|e| e.contains("min_buffer_count > max_buffer_count")),
            "expected min_buffer_count > max_buffer_count error, got {count_errors:?}"
        );

        // `secure_required && cpu_usage` rejected for single participant (even when a secure heap
        // is registered and `inaccessible_domain_supported` is enabled).
        ctx.secure_heaps.push(sysmem_version::make_heap("TEST_SECURE_HEAP", 0));
        let bad_secure_cpu = ConstraintsEntry {
            constraints: fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                min_buffer_count: Some(1),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(4096),
                    secure_required: Some(true),
                    cpu_domain_supported: Some(true),
                    inaccessible_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
            must_match_settings: None,
            node_id: None,
        };
        assert!(combine_constraints(&mut ctx, vec![bad_secure_cpu]).is_none());
        let secure_errors = ctx.take_errors();
        assert!(
            secure_errors.iter().any(|e| e.contains("IsCpuUsage() && secure_required")),
            "expected IsCpuUsage() && secure_required error, got {secure_errors:?}"
        );
    }
}
