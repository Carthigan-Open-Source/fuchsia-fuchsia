// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Pixel format / modifier, token group edge-case, alpha, node tracking, padding, and tiled
//! image format integration tests for `sysmem-test-v2`.

use crate::helpers::{
    AllocatorV2, Format, INF, convert_token_to_collection_v2, create_group_under_token_v2,
    create_initial_token_v2, create_token_under_group_v2, create_token_under_token_v2,
    has_alpha_or_x, is_yuv, make_single_participant_collection_v2, set_heap_constraints_v2,
    set_min_camping_constraints_v2, set_picky_constraints_v2,
    set_pixel_format_modifier_constraints_v2, set_specific_constraints_v2,
};
use fidl::endpoints::{SynchronousProxy as _, create_endpoints};
use fidl_fuchsia_images2 as fimages2;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fuchsia_component::client::connect_to_protocol_sync;
use image_format::{
    constraints_to_image_format, image_size, is_non_tiled_single_plane,
    stride_bytes_per_width_pixel, surface_height_min_divisor, surface_width_min_divisor,
};
use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng as _};
use sysmem_test_common::{get_related_koid, nanosleep_duration, serial_test_lock};

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

fn lcm_u32(a: u32, b: u32) -> u32 {
    if a == 0 || b == 0 { 0 } else { (a / gcd_u32(a, b)) * b }
}

fn round_down_u64(value: u64, divisor: u64) -> u64 {
    (value / divisor) * divisor
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_modifier_do_not_care() {
    let _serial = serial_test_lock();

    // These modifiers should succeed, in either accumulation order.
    let mut modifiers = [
        // explicit PixelFormatModifier::DoNotCare, with usage
        fimages2::PixelFormatModifier::DoNotCare,
        // specific pixel_format_modifier, with usage
        fimages2::PixelFormatModifier::IntelI915XTiled,
    ];

    for iteration in 0..2 {
        if iteration == 1 {
            modifiers.swap(0, 1);
        }

        let parent_token = create_initial_token_v2();
        let child_token = create_token_under_token_v2(&parent_token);

        let parent_collection = convert_token_to_collection_v2(parent_token);
        let child_collection = convert_token_to_collection_v2(child_token);

        set_pixel_format_modifier_constraints_v2(
            &parent_collection,
            &[Format::new(Some(fimages2::PixelFormat::R8G8B8A8), Some(modifiers[0]))],
            true,
            false,
            None,
        );
        set_pixel_format_modifier_constraints_v2(
            &child_collection,
            &[Format::new(Some(fimages2::PixelFormat::R8G8B8A8), Some(modifiers[1]))],
            true,
            false,
            None,
        );

        let parent_wait_result = parent_collection
            .wait_for_all_buffers_allocated(INF)
            .expect("parent WaitForAllBuffersAllocated FIDL")
            .expect("parent WaitForAllBuffersAllocated");
        let _child_wait_result = child_collection
            .wait_for_all_buffers_allocated(INF)
            .expect("child WaitForAllBuffersAllocated FIDL")
            .expect("child WaitForAllBuffersAllocated");

        let image_constraints = parent_wait_result
            .buffer_collection_info
            .unwrap()
            .settings
            .unwrap()
            .image_format_constraints
            .unwrap();
        assert_eq!(image_constraints.pixel_format.unwrap(), fimages2::PixelFormat::R8G8B8A8);
        assert_eq!(
            image_constraints.pixel_format_modifier.unwrap(),
            fimages2::PixelFormatModifier::IntelI915XTiled
        );
    }
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_modifier_no_usage_default_do_not_care() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[Format::new(Some(fimages2::PixelFormat::R8G8B8A8), None)],
        false,
        false,
        None,
    );
    set_pixel_format_modifier_constraints_v2(
        &child_collection,
        &[Format::new(
            Some(fimages2::PixelFormat::R8G8B8A8),
            Some(fimages2::PixelFormatModifier::IntelI915XTiled),
        )],
        true,
        false,
        None,
    );

    let parent_wait_result = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated");
    let _child_wait_result = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated");

    let image_constraints = parent_wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(image_constraints.pixel_format.unwrap(), fimages2::PixelFormat::R8G8B8A8);
    assert_eq!(
        image_constraints.pixel_format_modifier.unwrap(),
        fimages2::PixelFormatModifier::IntelI915XTiled
    );
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_modifier_pixel_format_do_not_care_but_constrain_pixel_format_modifier() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[Format::new(
            Some(fimages2::PixelFormat::R8G8B8A8),
            Some(fimages2::PixelFormatModifier::DoNotCare),
        )],
        true,
        false,
        None,
    );
    set_pixel_format_modifier_constraints_v2(
        &child_collection,
        &[Format::new(
            Some(fimages2::PixelFormat::DoNotCare),
            Some(fimages2::PixelFormatModifier::IntelI915XTiled),
        )],
        true,
        false,
        None,
    );

    let parent_wait_result = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated");
    let _child_wait_result = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated");

    let image_constraints = parent_wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(image_constraints.pixel_format.unwrap(), fimages2::PixelFormat::R8G8B8A8);
    assert_eq!(
        image_constraints.pixel_format_modifier.unwrap(),
        fimages2::PixelFormatModifier::IntelI915XTiled
    );
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_modifier_pixel_format_do_not_care_implies_modifier_default_do_not_care()
{
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);
    let child2_token = create_token_under_token_v2(&child_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);
    let child2_collection = convert_token_to_collection_v2(child2_token);

    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[Format::new(
            Some(fimages2::PixelFormat::R8G8B8A8),
            Some(fimages2::PixelFormatModifier::DoNotCare),
        )],
        true,
        false,
        None,
    );
    // pixel_format DoNotCare implies modifier default DoNotCare, despite usage
    set_pixel_format_modifier_constraints_v2(
        &child_collection,
        &[Format::new(Some(fimages2::PixelFormat::DoNotCare), None)],
        true,
        false,
        None,
    );
    set_pixel_format_modifier_constraints_v2(
        &child2_collection,
        &[Format::new(
            Some(fimages2::PixelFormat::DoNotCare),
            Some(fimages2::PixelFormatModifier::IntelI915XTiled),
        )],
        true,
        false,
        None,
    );

    let parent_wait_result = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated");
    let _child_wait_result = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated");
    let _child2_wait_result = child2_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child2 WaitForAllBuffersAllocated FIDL")
        .expect("child2 WaitForAllBuffersAllocated");

    let image_constraints = parent_wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(image_constraints.pixel_format.unwrap(), fimages2::PixelFormat::R8G8B8A8);
    assert_eq!(
        image_constraints.pixel_format_modifier.unwrap(),
        fimages2::PixelFormatModifier::IntelI915XTiled
    );
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_modifier_specific_pixel_format_with_usage_defaults_to_linear() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[Format::new(
            Some(fimages2::PixelFormat::R8G8B8A8),
            Some(fimages2::PixelFormatModifier::DoNotCare),
        )],
        true,
        false,
        None,
    );
    // specific pixel_format with usage defaults to pixel_format_modifier linear
    set_pixel_format_modifier_constraints_v2(
        &child_collection,
        &[Format::new(Some(fimages2::PixelFormat::R8G8B8A8), None)],
        true,
        false,
        None,
    );

    let parent_wait_result = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated");
    let _child_wait_result = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated");

    let image_constraints = parent_wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(image_constraints.pixel_format.unwrap(), fimages2::PixelFormat::R8G8B8A8);
    assert_eq!(
        image_constraints.pixel_format_modifier.unwrap(),
        fimages2::PixelFormatModifier::Linear
    );
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_modifier_specific_pixel_format_without_usage_defaults_to_modifier_do_not_care()
 {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[Format::new(
            Some(fimages2::PixelFormat::R8G8B8A8),
            Some(fimages2::PixelFormatModifier::IntelI915XTiled),
        )],
        true,
        false,
        None,
    );
    // specific pixel_format without usage defaults to pixel_format_modifier DoNotCare
    set_pixel_format_modifier_constraints_v2(
        &child_collection,
        &[Format::new(Some(fimages2::PixelFormat::R8G8B8A8), None)],
        false,
        false,
        None,
    );

    let parent_wait_result = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated");
    let _child_wait_result = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated");

    let image_constraints = parent_wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(image_constraints.pixel_format.unwrap(), fimages2::PixelFormat::R8G8B8A8);
    assert_eq!(
        image_constraints.pixel_format_modifier.unwrap(),
        fimages2::PixelFormatModifier::IntelI915XTiled
    );
}

#[cfg_attr(test, test)]
pub(crate) fn vector_pixel_format_and_modifier() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[
            Format::new(
                Some(fimages2::PixelFormat::B8G8R8),
                Some(fimages2::PixelFormatModifier::Linear),
            ),
            Format::new(
                Some(fimages2::PixelFormat::R8G8B8A8),
                Some(fimages2::PixelFormatModifier::Linear),
            ),
        ],
        true,
        false,
        None,
    );
    set_pixel_format_modifier_constraints_v2(
        &child_collection,
        &[
            Format::new(
                Some(fimages2::PixelFormat::R8G8B8A8),
                Some(fimages2::PixelFormatModifier::Linear),
            ),
            Format::new(
                Some(fimages2::PixelFormat::B8G8R8A8),
                Some(fimages2::PixelFormatModifier::Linear),
            ),
        ],
        true,
        false,
        None,
    );

    let parent_wait_result = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated");
    let _child_wait_result = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated");

    let image_constraints = parent_wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(image_constraints.pixel_format.unwrap(), fimages2::PixelFormat::R8G8B8A8);
    assert_eq!(
        image_constraints.pixel_format_modifier.unwrap(),
        fimages2::PixelFormatModifier::Linear
    );
}

#[cfg_attr(test, test)]
pub(crate) fn vector_pixel_format_and_modifier_single_entry() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[Format::new(
            Some(fimages2::PixelFormat::R8G8B8A8),
            Some(fimages2::PixelFormatModifier::IntelI915XTiled),
        )],
        true,
        true,
        None,
    );
    set_pixel_format_modifier_constraints_v2(
        &child_collection,
        &[Format::new(
            Some(fimages2::PixelFormat::DoNotCare),
            Some(fimages2::PixelFormatModifier::DoNotCare),
        )],
        true,
        true,
        None,
    );

    let parent_wait_result = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated");
    let _child_wait_result = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated");

    let image_constraints = parent_wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(image_constraints.pixel_format.unwrap(), fimages2::PixelFormat::R8G8B8A8);
    assert_eq!(
        image_constraints.pixel_format_modifier.unwrap(),
        fimages2::PixelFormatModifier::IntelI915XTiled
    );
}

#[cfg_attr(test, test)]
pub(crate) fn vector_pixel_format_and_modifier_no_pixel_format_fails() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[
            Format::new(
                Some(fimages2::PixelFormat::R8G8B8A8),
                Some(fimages2::PixelFormatModifier::IntelI915XTiled),
            ),
            Format::new(
                Some(fimages2::PixelFormat::R8G8B8A8),
                Some(fimages2::PixelFormatModifier::IntelI915YTiled),
            ),
        ],
        true,
        false,
        None,
    );
    set_pixel_format_modifier_constraints_v2(
        &child_collection,
        &[
            Format::new(None, Some(fimages2::PixelFormatModifier::IntelI915XTiled)),
            Format::new(
                Some(fimages2::PixelFormat::R8G8B8A8),
                Some(fimages2::PixelFormatModifier::ArmAfbc16X16),
            ),
        ],
        true,
        false,
        None,
    );

    let parent_wait_result = parent_collection.wait_for_all_buffers_allocated(INF);
    assert!(!matches!(parent_wait_result, Ok(Ok(_))));
    let child_wait_result = child_collection.wait_for_all_buffers_allocated(INF);
    assert!(!matches!(child_wait_result, Ok(Ok(_))));

    // verify sysmem still alive (fail here if not, instead of failing in a subsequent test)
    let _token3 = create_initial_token_v2();
}

#[cfg_attr(test, test)]
pub(crate) fn vector_pixel_format_and_modifier_multiple_in_vector() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[
            Format::new(
                Some(fimages2::PixelFormat::B8G8R8A8),
                Some(fimages2::PixelFormatModifier::ArmAfbc16X16),
            ),
            Format::new(
                Some(fimages2::PixelFormat::R8G8B8A8),
                Some(fimages2::PixelFormatModifier::IntelI915XTiled),
            ),
        ],
        true,
        true,
        None,
    );
    set_pixel_format_modifier_constraints_v2(
        &child_collection,
        &[
            Format::new(
                Some(fimages2::PixelFormat::B8G8R8A8),
                Some(fimages2::PixelFormatModifier::IntelI915YTiled),
            ),
            Format::new(
                Some(fimages2::PixelFormat::R8G8B8A8),
                Some(fimages2::PixelFormatModifier::IntelI915XTiled),
            ),
        ],
        true,
        true,
        None,
    );

    let parent_wait_result = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated");
    let _child_wait_result = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated");

    let image_constraints = parent_wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(image_constraints.pixel_format.unwrap(), fimages2::PixelFormat::R8G8B8A8);
    assert_eq!(
        image_constraints.pixel_format_modifier.unwrap(),
        fimages2::PixelFormatModifier::IntelI915XTiled
    );
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_and_modifier_separate_duplicated_format_fails() {
    let _serial = serial_test_lock();

    for is_failure_case in [false, true] {
        let token = create_initial_token_v2();
        let collection = convert_token_to_collection_v2(token);

        let format = Format::new(
            Some(fimages2::PixelFormat::R8G8B8A8),
            Some(fimages2::PixelFormatModifier::IntelI915XTiled),
        );
        let mut formats = vec![format];
        if is_failure_case {
            // another instance of same format will cause failure below
            formats.push(format);
        }

        let image_format_constraints = formats
            .iter()
            .map(|f| fsysmem2::ImageFormatConstraints {
                pixel_format: f.pixel_format,
                pixel_format_modifier: f.pixel_format_modifier,
                min_size: Some(fmath::SizeU { width: 64, height: 64 }),
                color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                ..Default::default()
            })
            .collect();

        let constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
                ..Default::default()
            }),
            min_buffer_count: Some(1),
            image_format_constraints: Some(image_format_constraints),
            ..Default::default()
        };

        let set_constraints_result =
            collection.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            });
        assert!(set_constraints_result.is_ok());

        let wait_result = collection.wait_for_all_buffers_allocated(INF);
        if is_failure_case {
            assert!(!matches!(wait_result, Ok(Ok(_))));
        } else {
            assert!(matches!(wait_result, Ok(Ok(_))));
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_and_modifier_together_duplicated_format_fails() {
    let _serial = serial_test_lock();

    for is_failure_case in [false, true] {
        let token = create_initial_token_v2();
        let collection = convert_token_to_collection_v2(token);

        let format = Format::new(
            Some(fimages2::PixelFormat::R8G8B8A8),
            Some(fimages2::PixelFormatModifier::IntelI915XTiled),
        );
        let mut formats = vec![format];
        if is_failure_case {
            // another instance of same format will cause failure below
            formats.push(format);
        }

        let pixel_format_and_modifiers = formats
            .iter()
            .map(|f| fsysmem2::PixelFormatAndModifier {
                pixel_format: f.pixel_format.unwrap(),
                pixel_format_modifier: f.pixel_format_modifier.unwrap(),
            })
            .collect();

        let constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
                ..Default::default()
            }),
            min_buffer_count: Some(1),
            image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                pixel_format_and_modifiers: Some(pixel_format_and_modifiers),
                min_size: Some(fmath::SizeU { width: 64, height: 64 }),
                color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                ..Default::default()
            }]),
            ..Default::default()
        };

        let set_constraints_result =
            collection.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            });
        assert!(set_constraints_result.is_ok());

        let wait_result = collection.wait_for_all_buffers_allocated(INF);
        if is_failure_case {
            assert!(!matches!(wait_result, Ok(Ok(_))));
        } else {
            assert!(matches!(wait_result, Ok(Ok(_))));
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_do_not_care_combined_with_pixel_format_modifier_do_not_care() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[Format::new(
            Some(fimages2::PixelFormat::R8G8B8A8),
            Some(fimages2::PixelFormatModifier::DoNotCare),
        )],
        true,
        false,
        None,
    );
    set_pixel_format_modifier_constraints_v2(
        &child_collection,
        &[Format::new(
            Some(fimages2::PixelFormat::DoNotCare),
            Some(fimages2::PixelFormatModifier::IntelI915XTiled),
        )],
        true,
        false,
        None,
    );

    let parent_wait_result = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated");
    let _child_wait_result = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated");

    let image_constraints = parent_wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(image_constraints.pixel_format.unwrap(), fimages2::PixelFormat::R8G8B8A8);
    assert_eq!(
        image_constraints.pixel_format_modifier.unwrap(),
        fimages2::PixelFormatModifier::IntelI915XTiled
    );
}

#[cfg_attr(test, test)]
pub(crate) fn redundant_more_picky_pixel_format_fails() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[Format::new(
            Some(fimages2::PixelFormat::R8G8B8A8),
            Some(fimages2::PixelFormatModifier::DoNotCare),
        )],
        true,
        false,
        None,
    );
    // Not allowed to specify two entries where one covers the other.
    set_pixel_format_modifier_constraints_v2(
        &child_collection,
        &[
            Format::new(
                Some(fimages2::PixelFormat::DoNotCare),
                Some(fimages2::PixelFormatModifier::IntelI915XTiled),
            ),
            Format::new(
                Some(fimages2::PixelFormat::R8G8B8A8),
                Some(fimages2::PixelFormatModifier::IntelI915XTiled),
            ),
        ],
        true,
        false,
        None,
    );

    let parent_wait_result = parent_collection.wait_for_all_buffers_allocated(INF);
    assert!(!matches!(parent_wait_result, Ok(Ok(_))));
    let child_wait_result = child_collection.wait_for_all_buffers_allocated(INF);
    assert!(!matches!(child_wait_result, Ok(Ok(_))));
}

#[cfg_attr(test, test)]
pub(crate) fn redundant_more_picky_pixel_format_modifier_fails() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    // Not allowed to specify two entries where one covers the other.
    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[
            Format::new(
                Some(fimages2::PixelFormat::R8G8B8A8),
                Some(fimages2::PixelFormatModifier::DoNotCare),
            ),
            Format::new(
                Some(fimages2::PixelFormat::R8G8B8A8),
                Some(fimages2::PixelFormatModifier::IntelI915XTiled),
            ),
        ],
        true,
        false,
        None,
    );
    set_pixel_format_modifier_constraints_v2(
        &child_collection,
        &[Format::new(
            Some(fimages2::PixelFormat::DoNotCare),
            Some(fimages2::PixelFormatModifier::IntelI915XTiled),
        )],
        true,
        false,
        None,
    );

    let parent_wait_result = parent_collection.wait_for_all_buffers_allocated(INF);
    assert!(!matches!(parent_wait_result, Ok(Ok(_))));
    let child_wait_result = child_collection.wait_for_all_buffers_allocated(INF);
    assert!(!matches!(child_wait_result, Ok(Ok(_))));
}

#[cfg_attr(test, test)]
pub(crate) fn redundant_more_picky_format_fails() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let parent_collection = convert_token_to_collection_v2(parent_token);

    // Not allowed to specify two entries where one covers the other.
    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[
            Format::new(
                Some(fimages2::PixelFormat::DoNotCare),
                Some(fimages2::PixelFormatModifier::DoNotCare),
            ),
            Format::new(
                Some(fimages2::PixelFormat::R8G8B8A8),
                Some(fimages2::PixelFormatModifier::IntelI915XTiled),
            ),
        ],
        true,
        false,
        None,
    );

    let parent_wait_result = parent_collection.wait_for_all_buffers_allocated(INF);
    assert!(!matches!(parent_wait_result, Ok(Ok(_))));
}

#[cfg_attr(test, test)]
pub(crate) fn implied_non_supported_format_does_not_force_failure() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    // Mjpeg isn't supported as of this comment regardless of tiling, but because it only becomes a
    // specific format during DoNotCare processing, it gets filtered out instead of forcing failure.
    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[
            Format::new(
                Some(fimages2::PixelFormat::R8G8B8A8),
                Some(fimages2::PixelFormatModifier::DoNotCare),
            ),
            Format::new(
                Some(fimages2::PixelFormat::Mjpeg),
                Some(fimages2::PixelFormatModifier::DoNotCare),
            ),
        ],
        true,
        false,
        None,
    );
    set_pixel_format_modifier_constraints_v2(
        &child_collection,
        &[Format::new(
            Some(fimages2::PixelFormat::DoNotCare),
            Some(fimages2::PixelFormatModifier::IntelI915XTiled),
        )],
        true,
        false,
        None,
    );

    let parent_wait_result = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated");
    let _child_wait_result = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated");

    let image_constraints = parent_wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(image_constraints.pixel_format.unwrap(), fimages2::PixelFormat::R8G8B8A8);
    assert_eq!(
        image_constraints.pixel_format_modifier.unwrap(),
        fimages2::PixelFormatModifier::IntelI915XTiled
    );
}

#[cfg_attr(test, test)]
pub(crate) fn implied_non_supported_colorspace_does_not_force_failure() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    {
        // scope parent constraints
        let constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
                ..Default::default()
            }),
            min_buffer_count: Some(1),
            image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                pixel_format_modifier: Some(fimages2::PixelFormatModifier::DoNotCare),
                min_size: Some(fmath::SizeU { width: 64, height: 64 }),
                color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let set_constraints_result =
            parent_collection.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            });
        assert!(set_constraints_result.is_ok());
    }

    {
        // scope child constraints
        let constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
                ..Default::default()
            }),
            min_buffer_count: Some(1),
            image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                pixel_format: Some(fimages2::PixelFormat::DoNotCare),
                pixel_format_modifier: Some(fimages2::PixelFormatModifier::IntelI915XTiled),
                min_size: Some(fmath::SizeU { width: 64, height: 64 }),
                // Rec2020 isn't supported with R8G8B8A8, but because this ifc entry has a
                // DoNotCare, the server will filter out the unsupported color space when combining
                // with R8G8B8A8 from other participant instead of failing the allocation.
                color_spaces: Some(vec![fimages2::ColorSpace::Srgb, fimages2::ColorSpace::Rec2020]),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let set_constraints_result =
            child_collection.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            });
        assert!(set_constraints_result.is_ok());
    }

    let parent_wait_result = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated");
    let _child_wait_result = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated");

    let image_constraints = parent_wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(image_constraints.pixel_format.unwrap(), fimages2::PixelFormat::R8G8B8A8);
    assert_eq!(
        image_constraints.pixel_format_modifier.unwrap(),
        fimages2::PixelFormatModifier::IntelI915XTiled
    );
}

#[cfg_attr(test, test)]
pub(crate) fn combineable_formats_from_single_participant_fails() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let parent_collection = convert_token_to_collection_v2(parent_token);

    // Not allowed to specify two entries where one covers the other.
    set_pixel_format_modifier_constraints_v2(
        &parent_collection,
        &[
            Format::new(
                Some(fimages2::PixelFormat::R8G8B8A8),
                Some(fimages2::PixelFormatModifier::DoNotCare),
            ),
            Format::new(
                Some(fimages2::PixelFormat::DoNotCare),
                Some(fimages2::PixelFormatModifier::IntelI915XTiled),
            ),
        ],
        true,
        false,
        None,
    );

    let parent_wait_result = parent_collection.wait_for_all_buffers_allocated(INF);
    assert!(!matches!(parent_wait_result, Ok(Ok(_))));
}

#[cfg_attr(test, test)]
pub(crate) fn duplicate_sync_rights_attenuation_mask_zero_fails() {
    let _serial = serial_test_lock();

    let parent = create_initial_token_v2();
    let request = fsysmem2::BufferCollectionTokenDuplicateSyncRequest {
        rights_attenuation_masks: Some(vec![zx::Rights::empty(), zx::Rights::empty()]),
        ..Default::default()
    };
    let duplicate_sync_result = parent.duplicate_sync(&request, INF);
    assert!(duplicate_sync_result.is_err());
}

#[cfg_attr(test, test)]
pub(crate) fn buffer_collection_token_group_create_child_zero_attenuation_mask_fails() {
    let _serial = serial_test_lock();

    let parent = create_initial_token_v2();
    let group = create_group_under_token_v2(&parent);
    let (_child_client, child_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let create_child_result =
        group.create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
            rights_attenuation_mask: Some(zx::Rights::empty()),
            token_request: Some(child_server),
            ..Default::default()
        });
    // one-way, so no failure yet
    assert!(create_child_result.is_ok());

    // We shouldn't have to wait anywhere near this long, but to avoid flakes we won't fail the test
    // until it's very clear that sysmem hasn't failed the buffer collection despite zero
    // attenuation mask.
    const WAIT_DURATION: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(10);
    let start_wait = zx::MonotonicInstant::get();
    loop {
        // give up after WAIT_DURATION
        assert!(zx::MonotonicInstant::get() < start_wait + WAIT_DURATION);
        if parent.sync(INF).is_ok() {
            // wait longer for async failure
            nanosleep_duration(zx::MonotonicDuration::from_millis(10));
        } else {
            // expected failure seen - pass
            break;
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn buffer_collection_token_group_create_children_zero_attenuation_mask_fails() {
    let _serial = serial_test_lock();

    let parent = create_initial_token_v2();
    let group = create_group_under_token_v2(&parent);
    let request = fsysmem2::BufferCollectionTokenGroupCreateChildrenSyncRequest {
        rights_attenuation_masks: Some(vec![zx::Rights::empty(), zx::Rights::empty()]),
        ..Default::default()
    };
    let create_sync_result = group.create_children_sync(&request, INF);
    assert!(create_sync_result.is_err());
}

#[cfg_attr(test, test)]
pub(crate) fn buffer_collection_token_group_release_before_all_children_present_fails() {
    let _serial = serial_test_lock();

    let parent = create_initial_token_v2();
    let group = create_group_under_token_v2(&parent);
    let _child1 = create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS);

    // sending Release before AllChildrenPresent expected to cause buffer collection failure
    let close_result = group.release();
    // one-way message; no visible error yet
    assert!(close_result.is_ok());

    // We shouldn't have to wait anywhere near this long, but to avoid flakes we won't fail the test
    // until it's very clear that sysmem hasn't failed the buffer collection despite Release before
    // AllChildrenPresent.
    const WAIT_DURATION: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(10);
    let start_wait = zx::MonotonicInstant::get();
    loop {
        // give up after WAIT_DURATION
        assert!(zx::MonotonicInstant::get() < start_wait + WAIT_DURATION);
        if parent.sync(INF).is_ok() {
            // failure due to Release before AllChildrenPresent takes effect async; try again
            nanosleep_duration(zx::MonotonicDuration::from_millis(10));
        } else {
            // expected failure seen - pass
            break;
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn heap_conflict_moves_to_next_group_child() {
    let _serial = serial_test_lock();

    let parent = create_initial_token_v2();
    let group = create_group_under_token_v2(&parent);
    let child1 = create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS);
    let child2 = create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS);

    let parent_collection = convert_token_to_collection_v2(parent);
    let child1_collection = convert_token_to_collection_v2(child1);
    let child2_collection = convert_token_to_collection_v2(child2);

    // Intentionally setting supported domains incompatible with goldfish device-local heap, which
    // only supports inaccessible domain. We expect allocation to succeed when the group tries
    // child2 (after having tried child1 unsuccessfully first).
    set_heap_constraints_v2(&parent_collection, &[], true, false);
    assert!(group.all_children_present().is_ok());
    set_heap_constraints_v2(
        &child1_collection,
        &[bind_fuchsia_goldfish_platform_sysmem_heap::HEAP_TYPE_DEVICE_LOCAL],
        true,
        true,
    );
    set_heap_constraints_v2(&child2_collection, &[], true, false);

    let wait_result = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated");
    let info = wait_result.buffer_collection_info.unwrap();
    let heap = info.settings.unwrap().buffer_settings.unwrap().heap.unwrap();
    assert_eq!(heap.heap_type.as_deref(), Some(bind_fuchsia_sysmem_heap::HEAP_TYPE_SYSTEM_RAM));
    assert_eq!(heap.id, Some(0));
}

#[cfg_attr(test, test)]
pub(crate) fn require_bytes_per_row_at_pixel_boundary() {
    let _serial = serial_test_lock();

    for pixel_format in [fimages2::PixelFormat::R8G8B8, fimages2::PixelFormat::B8G8R8] {
        let parent = create_initial_token_v2();
        let parent_collection = convert_token_to_collection_v2(parent);

        let constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
                ..Default::default()
            }),
            min_buffer_count: Some(1),
            image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                pixel_format: Some(pixel_format),
                min_size: Some(fmath::SizeU { width: 64, height: 64 }),
                color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                bytes_per_row_divisor: Some(4),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let set_constraints_result =
            parent_collection.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            });
        assert!(set_constraints_result.is_ok());

        let wait_result = parent_collection
            .wait_for_all_buffers_allocated(INF)
            .expect("WaitForAllBuffersAllocated FIDL")
            .expect("WaitForAllBuffersAllocated");
        let ifc = wait_result
            .buffer_collection_info
            .unwrap()
            .settings
            .unwrap()
            .image_format_constraints
            .unwrap();
        assert_eq!(ifc.require_bytes_per_row_at_pixel_boundary, Some(false));
        assert_eq!(ifc.bytes_per_row_divisor, Some(4));
    }

    for pixel_format in [fimages2::PixelFormat::R8G8B8, fimages2::PixelFormat::B8G8R8] {
        let parent = create_initial_token_v2();
        let parent_collection = convert_token_to_collection_v2(parent);

        let constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
                ..Default::default()
            }),
            min_buffer_count: Some(1),
            image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                pixel_format: Some(pixel_format),
                min_size: Some(fmath::SizeU { width: 64, height: 64 }),
                color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                bytes_per_row_divisor: Some(4),
                require_bytes_per_row_at_pixel_boundary: Some(true),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let set_constraints_result =
            parent_collection.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            });
        assert!(set_constraints_result.is_ok());

        let wait_result = parent_collection
            .wait_for_all_buffers_allocated(INF)
            .expect("WaitForAllBuffersAllocated FIDL")
            .expect("WaitForAllBuffersAllocated");
        let ifc = wait_result
            .buffer_collection_info
            .unwrap()
            .settings
            .unwrap()
            .image_format_constraints
            .unwrap();
        assert_eq!(ifc.require_bytes_per_row_at_pixel_boundary, Some(true));
        assert_eq!(ifc.bytes_per_row_divisor, Some(12));
    }
}

#[cfg_attr(test, test)]
pub(crate) fn wait_for_all_buffers_allocated_error() {
    let _serial = serial_test_lock();

    {
        // test success
        let parent_token = create_initial_token_v2();
        let parent = convert_token_to_collection_v2(parent_token);
        set_min_camping_constraints_v2(&parent, 1, 0);
        let wait_new_result = parent
            .wait_for_all_buffers_allocated(INF)
            .expect("WaitForAllBuffersAllocated FIDL")
            .expect("WaitForAllBuffersAllocated");
        assert_eq!(1, wait_new_result.buffer_collection_info.unwrap().buffers.unwrap().len());
    }

    {
        // test failure
        let page_size = u64::from(zx::system_get_page_size());
        let parent_token = create_initial_token_v2();
        let child_token = create_token_under_token_v2(&parent_token);

        let parent = convert_token_to_collection_v2(parent_token);
        set_picky_constraints_v2(&parent, page_size);

        let child = convert_token_to_collection_v2(child_token);
        // won't work with parent's constraints
        set_picky_constraints_v2(&child, 2 * page_size);

        let wait_new_result = parent.wait_for_all_buffers_allocated(INF);
        assert!(!matches!(&wait_new_result, Ok(Ok(_))));
        // The sysmem2 protocols don't use epitaphs, so if a WaitForAllBuffersAllocated is too
        // late, it'll just see that the channel closed, not any particular error code.
        assert!(matches!(
            &wait_new_result,
            Err(_) | Ok(Err(fsysmem2::Error::ConstraintsIntersectionEmpty))
        ));
    }
}

#[cfg_attr(test, test)]
pub(crate) fn allocate_r8g8b8x8_deprecated() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let parent = convert_token_to_collection_v2(parent_token);
    set_pixel_format_modifier_constraints_v2(
        &parent,
        &[Format::new(
            Some(fimages2::PixelFormat::R8G8B8X8),
            Some(fimages2::PixelFormatModifier::Linear),
        )],
        true,
        false,
        None,
    );
    let wait_result = parent
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated");
    let ifc = wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(fimages2::PixelFormat::R8G8B8X8, ifc.pixel_format.unwrap());
    assert_eq!(fimages2::PixelFormatModifier::Linear, ifc.pixel_format_modifier.unwrap());
}

#[cfg_attr(test, test)]
pub(crate) fn allocate_b8g8r8x8_deprecated() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let parent = convert_token_to_collection_v2(parent_token);
    set_pixel_format_modifier_constraints_v2(
        &parent,
        &[Format::new(
            Some(fimages2::PixelFormat::B8G8R8X8),
            Some(fimages2::PixelFormatModifier::Linear),
        )],
        true,
        false,
        None,
    );
    let wait_result = parent
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated");
    let ifc = wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(fimages2::PixelFormat::B8G8R8X8, ifc.pixel_format.unwrap());
    assert_eq!(fimages2::PixelFormatModifier::Linear, ifc.pixel_format_modifier.unwrap());
}

#[cfg_attr(test, test)]
pub(crate) fn allocate_r8g8b8x8() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let parent = convert_token_to_collection_v2(parent_token);
    set_pixel_format_modifier_constraints_v2(
        &parent,
        &[Format::new(
            Some(fimages2::PixelFormat::R8G8B8A8),
            Some(fimages2::PixelFormatModifier::Linear),
        )],
        true,
        false,
        Some(false),
    );
    let wait_result = parent
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated");
    let ifc = wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(fimages2::PixelFormat::R8G8B8A8, ifc.pixel_format.unwrap());
    assert_eq!(fimages2::PixelFormatModifier::Linear, ifc.pixel_format_modifier.unwrap());
    assert_eq!(ifc.is_alpha_present, Some(false));
}

#[cfg_attr(test, test)]
pub(crate) fn allocate_b8g8r8x8() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let parent = convert_token_to_collection_v2(parent_token);
    set_pixel_format_modifier_constraints_v2(
        &parent,
        &[Format::new(
            Some(fimages2::PixelFormat::B8G8R8A8),
            Some(fimages2::PixelFormatModifier::Linear),
        )],
        true,
        false,
        Some(false),
    );
    let wait_result = parent
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated");
    let ifc = wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    assert_eq!(fimages2::PixelFormat::B8G8R8A8, ifc.pixel_format.unwrap());
    assert_eq!(fimages2::PixelFormatModifier::Linear, ifc.pixel_format_modifier.unwrap());
    assert_eq!(ifc.is_alpha_present, Some(false));
}

#[cfg_attr(test, test)]
#[allow(deprecated)]
pub(crate) fn v1_connect_to_v2_allocator() {
    let _serial = serial_test_lock();

    for has_debug_info in [false, true] {
        let v1_allocator = connect_to_protocol_sync::<fidl_fuchsia_sysmem::AllocatorMarker>()
            .expect("connect to fuchsia.sysmem.Allocator");

        if has_debug_info {
            // Set debug info on the v1 allocator to cover the code that copies the debug info from
            // v1 allocator to v2 allocator.
            let v1_set_debug_info_result =
                v1_allocator.set_debug_client_info("V1ConnectToV2Allocator set this name", 12);
            assert!(v1_set_debug_info_result.is_ok());
        }

        let (v2_allocator_client, v2_allocator_server) =
            create_endpoints::<fsysmem2::AllocatorMarker>();
        let connect_result = v1_allocator.connect_to_sysmem2_allocator(v2_allocator_server);
        assert!(connect_result.is_ok());
        let allocator = AllocatorV2::new(v2_allocator_client.into_channel());

        let token = create_initial_token_v2();

        let validate_request = fsysmem2::AllocatorValidateBufferCollectionTokenRequest {
            token_server_koid: Some(
                get_related_koid(token.as_channel().as_handle_ref()).raw_koid(),
            ),
            ..Default::default()
        };
        let validate_result = allocator
            .validate_buffer_collection_token(&validate_request, INF)
            .expect("ValidateBufferCollectionToken");
        assert_eq!(validate_result.is_known, Some(true));
    }
}

#[cfg_attr(test, test)]
pub(crate) fn is_alpha_present_field() {
    let _serial = serial_test_lock();

    const PIXEL_FORMATS: &[fimages2::PixelFormat] = &[
        fimages2::PixelFormat::R8G8B8A8,
        fimages2::PixelFormat::B8G8R8A8,
        fimages2::PixelFormat::I420,
        fimages2::PixelFormat::M420,
        fimages2::PixelFormat::Nv12,
        fimages2::PixelFormat::Yuy2,
        fimages2::PixelFormat::Yv12,
        fimages2::PixelFormat::B8G8R8,
        fimages2::PixelFormat::R5G6B5,
        fimages2::PixelFormat::R3G3B2,
        fimages2::PixelFormat::R2G2B2X2,
        fimages2::PixelFormat::L8,
        fimages2::PixelFormat::R8,
        fimages2::PixelFormat::R8G8,
        fimages2::PixelFormat::A2R10G10B10,
        fimages2::PixelFormat::A2B10G10R10,
        fimages2::PixelFormat::P010,
        fimages2::PixelFormat::R8G8B8,
    ];

    for &pixel_format in PIXEL_FORMATS {
        for is_field_set in 0..4u32 {
            for is_field_true in 0..4u32 {
                let parent_field_set = (is_field_set & 0x1) != 0;
                let child_field_set = (is_field_set & 0x2) != 0;
                let parent_field_true = (is_field_true & 0x1) != 0;
                let child_field_true = (is_field_true & 0x2) != 0;

                println!(
                    "pixel_format: {} parent_field_set: {} child_field_set: {} \
                     parent_field_true: {} child_field_true: {}",
                    pixel_format.into_primitive(),
                    u32::from(parent_field_set),
                    u32::from(child_field_set),
                    u32::from(parent_field_true),
                    u32::from(child_field_true),
                );

                let parent_token = create_initial_token_v2();
                let child_token = create_token_under_token_v2(&parent_token);

                let parent_collection = convert_token_to_collection_v2(parent_token);
                let child_collection = convert_token_to_collection_v2(child_token);

                let color_space = if pixel_format == fimages2::PixelFormat::P010 {
                    fimages2::ColorSpace::Rec2100
                } else if is_yuv(pixel_format) {
                    fimages2::ColorSpace::Rec709
                } else {
                    fimages2::ColorSpace::Srgb
                };

                let mut constraints = fsysmem2::BufferCollectionConstraints {
                    min_buffer_count: Some(1),
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
                        ..Default::default()
                    }),
                    image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                        pixel_format: Some(pixel_format),
                        color_spaces: Some(vec![color_space]),
                        min_size: Some(fmath::SizeU { width: 64, height: 64 }),
                        ..Default::default()
                    }]),
                    ..Default::default()
                };

                let setup_field = |constraints: &mut fsysmem2::BufferCollectionConstraints,
                                   is_set: bool,
                                   is_true: bool| {
                    constraints.image_format_constraints.as_mut().unwrap()[0].is_alpha_present =
                        if is_set { Some(is_true) } else { None };
                };

                setup_field(&mut constraints, parent_field_set, parent_field_true);
                let parent_set_constraints_result = parent_collection.set_constraints(
                    fsysmem2::BufferCollectionSetConstraintsRequest {
                        // intentional copy/clone
                        constraints: Some(constraints.clone()),
                        ..Default::default()
                    },
                );
                assert!(parent_set_constraints_result.is_ok());

                setup_field(&mut constraints, child_field_set, child_field_true);
                let child_set_constraints_result = child_collection.set_constraints(
                    fsysmem2::BufferCollectionSetConstraintsRequest {
                        constraints: Some(constraints),
                        ..Default::default()
                    },
                );
                assert!(child_set_constraints_result.is_ok());

                let wait_result = parent_collection.wait_for_all_buffers_allocated(INF);
                if parent_field_set && child_field_set && parent_field_true != child_field_true {
                    assert!(!matches!(wait_result, Ok(Ok(_))));
                    continue;
                }
                let wait_response = wait_result
                    .expect("WaitForAllBuffersAllocated FIDL")
                    .expect("WaitForAllBuffersAllocated");
                let result_ifc = wait_response
                    .buffer_collection_info
                    .unwrap()
                    .settings
                    .unwrap()
                    .image_format_constraints
                    .unwrap();
                let either_participant_field_set = parent_field_set || child_field_set;
                let expect_field_set = either_participant_field_set && has_alpha_or_x(pixel_format);
                assert_eq!(expect_field_set, result_ifc.is_alpha_present.is_some());
                if expect_field_set {
                    let expected_value = if parent_field_set {
                        parent_field_true
                    } else if child_field_set {
                        child_field_true
                    } else {
                        unreachable!()
                    };
                    assert_eq!(expected_value, result_ifc.is_alpha_present.unwrap());
                }
            }
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn attach_node_tracking() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let (client_end, server_end) = zx::EventPair::create();
    let node_tracking_result =
        parent_token.attach_node_tracking(fsysmem2::NodeAttachNodeTrackingRequest {
            server_end: Some(server_end),
            ..Default::default()
        });
    assert!(node_tracking_result.is_ok());

    let _parent = convert_token_to_collection_v2(parent_token);
    let child = convert_token_to_collection_v2(child_token);

    // should time out because the server_end was attached, not dropped
    let wait_status = client_end
        .wait_one(
            zx::Signals::EVENTPAIR_PEER_CLOSED,
            zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(200)),
        )
        .to_result();
    assert_eq!(wait_status, Err(zx::Status::TIMED_OUT));

    drop(child);
    // We don't need to drop `_parent` because child failure (without SetDispensable or
    // AttachToken) will cause parent Node failure.

    let pending = client_end
        .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, INF)
        .to_result()
        .expect("wait for EVENTPAIR_PEER_CLOSED");
    assert!(pending.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_node_tracking_with_orphaned_node() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    let (client_end, server_end) = zx::EventPair::create();
    let node_tracking_result =
        parent_token.attach_node_tracking(fsysmem2::NodeAttachNodeTrackingRequest {
            server_end: Some(server_end),
            ..Default::default()
        });
    assert!(node_tracking_result.is_ok());

    let parent = convert_token_to_collection_v2(parent_token);
    let child = convert_token_to_collection_v2(child_token);

    set_min_camping_constraints_v2(&parent, 1, 0);
    let release_result = parent.release();
    assert!(release_result.is_ok());
    drop(parent);

    // should time out because the parent was Release()ed before dropping parent, so the attached
    // server_end stays attached to the orphaned parent node
    let wait_status = client_end
        .wait_one(
            zx::Signals::EVENTPAIR_PEER_CLOSED,
            zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(200)),
        )
        .to_result();
    assert_eq!(wait_status, Err(zx::Status::TIMED_OUT));

    // Now drop child, which will cause the orphaned parent node to be cleaned up also, which drops
    // the server_end
    drop(child);

    // verify server_end was dropped
    let pending = client_end
        .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, INF)
        .to_result()
        .expect("wait for EVENTPAIR_PEER_CLOSED");
    assert!(pending.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_node_tracking_count_limit() {
    let _serial = serial_test_lock();

    const NOT_QUITE_TOO_MANY: u32 = 256;
    let parent_token = create_initial_token_v2();
    let mut client_ends = Vec::new();
    let mut attach_one = || {
        let (client_end, server_end) = zx::EventPair::create();
        let node_tracking_result =
            parent_token.attach_node_tracking(fsysmem2::NodeAttachNodeTrackingRequest {
                server_end: Some(server_end),
                ..Default::default()
            });
        // is_ok() even for the last one since AttachNodeTracking is a one-way message
        assert!(node_tracking_result.is_ok());
        client_ends.push(client_end);
    };
    for _ in 0..NOT_QUITE_TOO_MANY {
        attach_one();
    }

    let sync_result_1 = parent_token.sync(INF);
    assert!(sync_result_1.is_ok());

    // this will trigger failure of parent_token
    attach_one();

    let sync_result_2 = parent_token.sync(INF);
    assert!(sync_result_2.is_err());
}

#[cfg_attr(test, test)]
pub(crate) fn page_for_pad_for_block_size_is_provided() {
    let _serial = serial_test_lock();

    const WIDTH: u32 = 450;
    const HEIGHT: u32 = 450;
    const BYTES_PER_PIXEL: u32 = 4;
    const BYTES_PER_ROW_DIVISOR: u32 = 64;
    let mut image_constraints = fsysmem2::ImageFormatConstraints {
        pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
        pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
        min_size: Some(fmath::SizeU { width: WIDTH, height: HEIGHT }),
        max_size: Some(fmath::SizeU { width: WIDTH, height: HEIGHT }),
        bytes_per_row_divisor: Some(BYTES_PER_ROW_DIVISOR),
        // `padded_size_from_block_size` can assert these are already set.
        size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
        max_bytes_per_row: Some(u32::MAX),
        ..Default::default()
    };

    let image_format = constraints_to_image_format(&image_constraints, WIDTH, HEIGHT)
        .expect("constraints_to_image_format");

    // Given constraints above, this is what goes into BufferMemorySettings.size_bytes.
    let without_blocks_bytes = image_size(&image_format).expect("image_size");
    const EXPECTED_WITHOUT_BLOCKS_BYTES: u64 =
        (BYTES_PER_PIXEL * WIDTH).next_multiple_of(BYTES_PER_ROW_DIVISOR) as u64 * HEIGHT as u64;
    assert_eq!(EXPECTED_WITHOUT_BLOCKS_BYTES, without_blocks_bytes);

    const BLOCK_SIZE: fmath::SizeU = fmath::SizeU { width: 4, height: 4 };
    image_constraints.pad_for_block_size = Some(BLOCK_SIZE);

    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");
    image_constraints.color_spaces = Some(vec![fimages2::ColorSpace::Passthrough]);
    let set_constraints_result =
        collection.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                min_buffer_count: Some(1),
                image_format_constraints: Some(vec![image_constraints]),
                ..Default::default()
            }),
            ..Default::default()
        });
    assert!(set_constraints_result.is_ok());

    let wait_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated");
    let buffer_collection_info = wait_result.buffer_collection_info.unwrap();
    let buffer_settings = buffer_collection_info.settings.unwrap().buffer_settings.unwrap();
    // This is large enough to store allocate_width, allocate_height (and possibly various other
    // sizes including sizes with greater width but smaller height and vice versa).
    let buffer_settings_size_bytes = buffer_settings.size_bytes.unwrap();
    assert_eq!(without_blocks_bytes, buffer_settings_size_bytes);

    let with_blocks_bytes = buffer_collection_info.buffers.unwrap()[0]
        .vmo
        .as_ref()
        .unwrap()
        .get_size()
        .expect("vmo.get_size");
    assert_ne!(with_blocks_bytes, 0);
    assert_eq!(with_blocks_bytes, buffer_settings.raw_vmo_size.unwrap());

    let page_size = u64::from(zx::system_get_page_size());
    let pages_without_blocks = without_blocks_bytes.next_multiple_of(page_size) / page_size;
    let pages_with_blocks = with_blocks_bytes.next_multiple_of(page_size) / page_size;

    // If this assert fails due to non-4KiB page size, please update this test to dynamically find a
    // case which will have more pages when the blocks are taken into account than when they're not.
    assert_eq!(page_size, 4 * 1024);

    assert_eq!(204, pages_without_blocks);
    assert_eq!(204, buffer_settings_size_bytes.next_multiple_of(page_size) / page_size);
    // While `padded_size_from_block_size` in general is only guaranteed to be an upper bound, when
    // min_size == max_size, it's an exact answer, at least given the specific constraints set above
    // and no future-added constraints set.
    assert_eq!(205, pages_with_blocks);
}

#[cfg_attr(test, test)]
pub(crate) fn page_for_pad_beyond_image_size_bytes_is_provided() {
    let _serial = serial_test_lock();

    for is_weak in [false, true] {
        const WIDTH: u32 = 450;
        const HEIGHT: u32 = 450;
        const BYTES_PER_PIXEL: u32 = 4;
        const BYTES_PER_ROW_DIVISOR: u32 = 64;
        let mut image_constraints = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
            min_size: Some(fmath::SizeU { width: WIDTH, height: HEIGHT }),
            max_size: Some(fmath::SizeU { width: WIDTH, height: HEIGHT }),
            bytes_per_row_divisor: Some(BYTES_PER_ROW_DIVISOR),
            size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            max_bytes_per_row: Some(u32::MAX),
            ..Default::default()
        };

        let image_format = constraints_to_image_format(&image_constraints, WIDTH, HEIGHT)
            .expect("constraints_to_image_format");

        // Given constraints above, this is what goes into BufferMemorySettings.size_bytes.
        let without_padding_bytes = image_size(&image_format).expect("image_size");
        const EXPECTED_WITHOUT_PADDING_BYTES: u64 =
            (BYTES_PER_PIXEL * WIDTH).next_multiple_of(BYTES_PER_ROW_DIVISOR) as u64
                * HEIGHT as u64;
        assert_eq!(EXPECTED_WITHOUT_PADDING_BYTES, without_padding_bytes);

        let page_size = u64::from(zx::system_get_page_size());
        image_constraints.pad_beyond_image_size_bytes = Some(page_size);

        let parent_token = create_initial_token_v2();
        let child_token = create_token_under_token_v2(&parent_token);
        if is_weak {
            let set_weak_result = child_token.set_weak();
            assert!(set_weak_result.is_ok());
        }
        let parent_collection = convert_token_to_collection_v2(parent_token);
        let child_collection = convert_token_to_collection_v2(child_token);

        let make_constraints = || {
            // Intentional clone so `make_constraints()` can be invoked for both parent and child.
            let mut sent_image_constraints = image_constraints.clone();
            sent_image_constraints.color_spaces = Some(vec![fimages2::ColorSpace::Passthrough]);
            fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    image_format_constraints: Some(vec![sent_image_constraints]),
                    ..Default::default()
                }),
                ..Default::default()
            }
        };

        let set_parent_constraints_result = parent_collection.set_constraints(make_constraints());
        assert!(set_parent_constraints_result.is_ok());

        let set_child_constraints_result = child_collection.set_constraints(make_constraints());
        assert!(set_child_constraints_result.is_ok());

        let wait_result = child_collection
            .wait_for_all_buffers_allocated(INF)
            .expect("child WaitForAllBuffersAllocated FIDL")
            .expect("child WaitForAllBuffersAllocated");
        let buffer_collection_info = wait_result.buffer_collection_info.unwrap();
        let buffer_settings = buffer_collection_info.settings.unwrap().buffer_settings.unwrap();
        // This is large enough to store allocate_width, allocate_height (and possibly various other
        // sizes including sizes with greater width but smaller height and vice versa).
        let buffer_settings_size_bytes = buffer_settings.size_bytes.unwrap();
        assert_eq!(without_padding_bytes, buffer_settings_size_bytes);

        let with_padding_bytes = buffer_collection_info.buffers.unwrap()[0]
            .vmo
            .as_ref()
            .unwrap()
            .get_size()
            .expect("vmo.get_size");
        assert_ne!(with_padding_bytes, 0);
        assert_eq!(with_padding_bytes, buffer_settings.raw_vmo_size.unwrap());

        let pages_without_padding = without_padding_bytes.next_multiple_of(page_size) / page_size;
        let pages_with_padding = with_padding_bytes.next_multiple_of(page_size) / page_size;

        // If this assert fails due to non-4KiB page size, please update this test to dynamically
        // find a case which will have more pages when `pad_beyond_image_size_bytes` padding is
        // taken into account than when it's not.
        assert_eq!(page_size, 4 * 1024);

        assert_eq!(204, pages_without_padding);
        assert_eq!(204, buffer_settings_size_bytes.next_multiple_of(page_size) / page_size);
        // `pad_beyond_image_size_bytes` requests one additional page of padding beyond the
        // unpadded image size.
        assert_eq!(205, pages_with_padding);
    }
}

#[cfg_attr(test, test)]
pub(crate) fn pad_for_block_size_mini_stress() {
    let _serial = serial_test_lock();

    // See `pad_for_block_size::tests::mini_stress` (and `mini_stress_2`) for unit tests that can
    // run `padded_size_from_block_size` many more times per second with much more varied parameters
    // since they don't allocate any buffers. Those unit tests can also check the return value from
    // `padded_size_from_block_size` at byte granularity instead of page granularity.

    // This is to avoid taking a lot longer on sanitizer builds or slow HW. We'll get most of our
    // probes from the faster HW and that's fine given the code under test isn't really HW-specific.
    const MAX_DURATION: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(3000);
    // Feel free to reduce this if a given device is just taking too long to do this many, but we
    // want to force some probes to avoid this test "passing" without doing much.
    const MIN_PROBES: u64 = 1000;
    // Don't do more than this many probes no matter how fast the HW is.
    const MAX_PROBES: u64 = 10_000_000;

    // How many unexpected failures from a given cause we collect before failing the test. More than
    // one example can help narrow down why it's failing.
    const COLLECT_UNEXPECTED_EXAMPLES_COUNT: u64 = 1;

    // Very roughly around a quarter of the probes are useful (last I checked). The rest exceed
    // `buffer_settings_size_bytes` (aka `BufferMemorySettings.size_bytes`).
    //
    // The sysmem allocation is for each outer try, the inner try is just a probe of whether an
    // image that should fit really will fit given that the image needs to be aligned up to block
    // size. So the probe count per outer try is relatively cheap.
    const INNER_TRIES_PER_OUTER_TRY: u64 = 100;

    const MIN_BLOCK_SIZE_DIM_LOG2: u32 = 1;
    const MAX_BLOCK_SIZE_DIM_LOG2: u32 = 5;
    const MIN_DIMENSION: u32 = 1;
    // While it's tempting to make this larger, keeping this within reason may increase the odds of
    // finding a bug by more frequently hitting cases along the edges of what's possible to allocate
    // within BufferMemorySettings.size_bytes.
    //
    // This does not always apply to max_size, which sometimes has max of {0x7FFFFFFF, 0xFFFFFFFF}.
    const MAX_DIMENSION: u32 = 768;
    const MIN_SIZE_ALIGNMENT_DIM_LOG2: u32 = 0;
    const MAX_SIZE_ALIGNMENT_DIM_LOG2: u32 = 5;
    // bytes_per_row_divisor is intentionally not required to be a power of 2
    const MIN_BYTES_PER_ROW_DIVISOR: u32 = 1;
    // the intent here is to throw in some curveball; this has "factor" in the name because the
    // block width * stride_bytes_per_width_pixel is the other factor
    const MAX_BYTES_PER_ROW_DIVISOR_FACTOR: u32 = 5;

    let seed: u32 = rand::random();
    println!("PadForBlockSizeMiniStress seed: {seed}");
    let mut prng = StdRng::seed_from_u64(u64::from(seed));

    // As of this comment, the PixelFormat values which can return true from
    // is_non_tiled_single_plane are as follows:
    const PIXEL_FORMATS: &[fimages2::PixelFormat] = &[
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
    // Currently there are no fuchsia.images2.PixelFormatModifier values which could return true
    // from is_non_tiled_single_plane other than Linear (whether that's by definition doesn't need
    // to be decided yet), so we always specify PixelFormatModifier::Linear.
    const LINEAR: fimages2::PixelFormatModifier = fimages2::PixelFormatModifier::Linear;
    for &pixel_format in PIXEL_FORMATS {
        assert!(is_non_tiled_single_plane(&fsysmem2::PixelFormatAndModifier {
            pixel_format,
            pixel_format_modifier: LINEAR,
        }));
    }

    const MAX_SIZE_NOT_CAPPED: fmath::SizeU =
        fmath::SizeU { width: 0x7FFF_FFFF, height: 0xFFFF_FFFF };

    #[derive(Default)]
    struct ResultCounts {
        padded_size_from_block_size_failed: u64,
        probe_image_constraints_to_format_non_aligned_failed_count: u64,
        probe_image_constraints_to_format_aligned_failed_count: u64,
        probe_exceeds_buffer_settings_size_bytes_count: u64,
        probe_image_with_blocks_bytes_too_low: u64,
        failed_to_allocate: u64,
        probe_success_count: u64,
    }

    impl Drop for ResultCounts {
        fn drop(&mut self) {
            println!(
                "padded_size_from_block_size_failed: {}",
                self.padded_size_from_block_size_failed
            );
            println!(
                "probe_image_constraints_to_format_non_aligned_failed_count: {}",
                self.probe_image_constraints_to_format_non_aligned_failed_count
            );
            println!(
                "probe_image_constraints_to_format_aligned_failed_count: {}",
                self.probe_image_constraints_to_format_aligned_failed_count
            );
            println!(
                "probe_exceeds_buffer_settings_size_bytes_count: {}",
                self.probe_exceeds_buffer_settings_size_bytes_count
            );
            println!(
                "probe_image_with_blocks_bytes_too_low: {}",
                self.probe_image_with_blocks_bytes_too_low
            );
            println!("failed_to_allocate: {}", self.failed_to_allocate);
            println!("probe_success_count: {}", self.probe_success_count);
        }
    }

    let mut result_counts = ResultCounts::default();

    let mut probe_count: u64 = 0;
    let begin_time = zx::MonotonicInstant::get();
    while result_counts.probe_success_count == 0
        || probe_count < MIN_PROBES
        || (probe_count < MAX_PROBES && (zx::MonotonicInstant::get() - begin_time) < MAX_DURATION)
    {
        let block_width =
            1u32 << prng.random_range(MIN_BLOCK_SIZE_DIM_LOG2..=MAX_BLOCK_SIZE_DIM_LOG2);
        let block_height =
            1u32 << prng.random_range(MIN_BLOCK_SIZE_DIM_LOG2..=MAX_BLOCK_SIZE_DIM_LOG2);
        let block_size = fmath::SizeU { width: block_width, height: block_height };
        let pixel_format = PIXEL_FORMATS[prng.random_range(0..PIXEL_FORMATS.len())];
        let pfm = fsysmem2::PixelFormatAndModifier { pixel_format, pixel_format_modifier: LINEAR };
        let stride_bytes_per_width_pixel =
            stride_bytes_per_width_pixel(&pfm).expect("stride_bytes_per_width_pixel");
        let bytes_per_row_divisor = lcm_u32(
            prng.random_range(MIN_BYTES_PER_ROW_DIVISOR..=MAX_BYTES_PER_ROW_DIVISOR_FACTOR),
            stride_bytes_per_width_pixel * block_size.width,
        );
        let size_alignment_width =
            1u32 << prng.random_range(MIN_SIZE_ALIGNMENT_DIM_LOG2..=MAX_SIZE_ALIGNMENT_DIM_LOG2);
        let size_alignment_height =
            1u32 << prng.random_range(MIN_SIZE_ALIGNMENT_DIM_LOG2..=MAX_SIZE_ALIGNMENT_DIM_LOG2);
        let format_width_divisor =
            surface_width_min_divisor(&pfm).expect("surface_width_min_divisor");
        let format_height_divisor =
            surface_height_min_divisor(&pfm).expect("surface_height_min_divisor");
        let alignment_width = lcm_u32(format_width_divisor, size_alignment_width);
        let alignment_height = lcm_u32(format_height_divisor, size_alignment_height);
        let allocate_width =
            prng.random_range(MIN_DIMENSION..=MAX_DIMENSION).next_multiple_of(alignment_width);
        let allocate_height =
            prng.random_range(MIN_DIMENSION..=MAX_DIMENSION).next_multiple_of(alignment_height);
        let min_size_width = prng.random_range(MIN_DIMENSION..=allocate_width);
        let min_size_height = prng.random_range(MIN_DIMENSION..=allocate_height);
        let is_max_size_capped = prng.random_range(0u32..=1) != 0;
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
        let is_bytes_per_row_capped = prng.random_range(0u32..=1) != 0;
        let min_max_bytes_per_row =
            (allocate_width * stride_bytes_per_width_pixel).next_multiple_of(bytes_per_row_divisor);
        // Clamp up to `min_max_bytes_per_row`: when `allocate_width` is near `MAX_DIMENSION` and
        // `bytes_per_row_divisor` is large (e.g., `lcm(5, 4 * 32) = 640`), rounding up can exceed
        // `MAX_DIMENSION * stride_bytes_per_width_pixel` and would otherwise invert the
        // `random_range` bounds.
        let max_max_bytes_per_row =
            (MAX_DIMENSION * stride_bytes_per_width_pixel).max(min_max_bytes_per_row);
        let max_bytes_per_row = if is_bytes_per_row_capped {
            prng.random_range(min_max_bytes_per_row..=max_max_bytes_per_row)
        } else {
            u32::MAX
        };

        let image_constraints = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(pixel_format),
            pixel_format_modifier: Some(LINEAR),
            // We separately require buffer_settings_size_bytes sufficient to store allocate_width,
            // allocate_height using an entry in required_max_size_list.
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

        let print_unexpected_failure_params =
            |image_constraints: &fsysmem2::ImageFormatConstraints,
             failure_name: &str,
             probe_size: Option<fmath::SizeU>| {
                println!("#### unexpected failure: {failure_name} ####");
                println!(
                    "pixel_format: {}",
                    image_constraints.pixel_format.unwrap().into_primitive()
                );
                println!(
                    "pixel_format_modifier: 0x{:x}",
                    image_constraints.pixel_format_modifier.unwrap().into_primitive()
                );
                let min_size = image_constraints.min_size.unwrap();
                println!("min_size: {{{}, {}}}", min_size.width, min_size.height);
                let required_0 = image_constraints.required_max_size_list.as_ref().unwrap()[0];
                println!(
                    "required_max_size_list[0]: {{{}, {}}}",
                    required_0.width, required_0.height
                );
                let pad_for_block_size = image_constraints.pad_for_block_size.unwrap();
                println!(
                    "pad_for_block_size: {{{}, {}}}",
                    pad_for_block_size.width, pad_for_block_size.height
                );
                let max_size = image_constraints.max_size.unwrap();
                println!("max_size: {{{}, {}}}", max_size.width, max_size.height);
                let bpr_div = image_constraints.bytes_per_row_divisor.unwrap();
                println!("bytes_per_row_divisor: 0x{bpr_div:x} {bpr_div}");
                let size_alignment = image_constraints.size_alignment.unwrap();
                println!("size_alignment: {{{}, {}}}", size_alignment.width, size_alignment.height);
                println!("max_bytes_per_row: {}", image_constraints.max_bytes_per_row.unwrap());
                if let Some(probe_size) = probe_size {
                    println!("probe_size: {{{}, {}}}", probe_size.width, probe_size.height);
                }
            };

        let image_format_result =
            constraints_to_image_format(&image_constraints, allocate_width, allocate_height);
        if image_format_result.is_err() {
            print_unexpected_failure_params(
                &image_constraints,
                "constraints_to_image_format(allocate_width, allocate_height)",
                None,
            );
            assert!(image_format_result.is_ok());
        }
        let image_format = image_format_result.unwrap();

        let without_blocks_bytes = image_size(&image_format).expect("image_size");
        let expected_without_blocks_bytes = (u64::from(stride_bytes_per_width_pixel)
            * u64::from(allocate_width))
        .next_multiple_of(u64::from(bytes_per_row_divisor))
            * u64::from(allocate_height);
        if expected_without_blocks_bytes != without_blocks_bytes {
            println!(
                "expected_without_blocks_bytes != without_blocks_bytes -- \
                 {expected_without_blocks_bytes} {without_blocks_bytes}"
            );
            print_unexpected_failure_params(
                &image_constraints,
                "expected_without_blocks_bytes != without_blocks_bytes",
                None,
            );
            assert_eq!(expected_without_blocks_bytes, without_blocks_bytes);
        }

        let collection =
            make_single_participant_collection_v2().expect("make_single_participant_collection_v2");
        // intentional copy/clone; test needs image_constraints further down
        let mut sent_image_constraints = image_constraints.clone();
        sent_image_constraints.color_spaces = Some(vec![fimages2::ColorSpace::Passthrough]);
        let set_constraints_result =
            collection.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    image_format_constraints: Some(vec![sent_image_constraints]),
                    ..Default::default()
                }),
                ..Default::default()
            });
        assert!(set_constraints_result.is_ok());
        let Ok(Ok(wait_response)) = collection.wait_for_all_buffers_allocated(INF) else {
            result_counts.failed_to_allocate += 1;
            continue;
        };
        let buffer_collection_info = wait_response.buffer_collection_info.unwrap();
        let settings = buffer_collection_info.settings.unwrap();
        let buffer_settings = settings.buffer_settings.unwrap();
        // This is large enough to store allocate_width, allocate_height (and possibly various other
        // sizes including sizes with greater width but smaller height and vice versa).
        let buffer_settings_size_bytes = buffer_settings.size_bytes.unwrap();

        let with_blocks_bytes = buffer_collection_info.buffers.unwrap()[0]
            .vmo
            .as_ref()
            .unwrap()
            .get_size()
            .expect("vmo.get_size");
        assert_ne!(with_blocks_bytes, 0);
        assert_eq!(with_blocks_bytes, buffer_settings.raw_vmo_size.unwrap());

        assert!(settings.image_format_constraints.is_some());
        let aggregated_image_constraints = settings.image_format_constraints.unwrap();

        let mut constraints_for_block_aligned = aggregated_image_constraints.clone();
        constraints_for_block_aligned.max_size = None;
        constraints_for_block_aligned.max_bytes_per_row = None;
        constraints_for_block_aligned.max_width_times_height = None;
        // the official size still satisfies size_alignment, but the padding from pad_for_block_size
        // is just padding, not official size
        constraints_for_block_aligned.size_alignment = None;

        let aggregated_bytes_per_row_divisor =
            aggregated_image_constraints.bytes_per_row_divisor.unwrap_or(1);
        let aggregated_max_bytes_per_row =
            aggregated_image_constraints.max_bytes_per_row.unwrap_or(u32::MAX);
        let aggregated_size_alignment = aggregated_image_constraints
            .size_alignment
            .unwrap_or(fmath::SizeU { width: 1, height: 1 });
        let aggregated_size_alignment_width = aggregated_size_alignment.width;
        let aggregated_size_alignment_height = aggregated_size_alignment.height;

        let min_probe_width = u64::from(aggregated_image_constraints.min_size.unwrap().width)
            .next_multiple_of(u64::from(aggregated_size_alignment_width));
        assert!(min_probe_width <= u64::from(u32::MAX));
        let mut max_probe_width = (buffer_settings_size_bytes
            / u64::from(stride_bytes_per_width_pixel))
            + (2 * u64::from(block_width));
        max_probe_width = max_probe_width.min(u64::from(max_size_width));
        max_probe_width = max_probe_width.min(
            round_down_u64(
                u64::from(aggregated_max_bytes_per_row),
                u64::from(aggregated_bytes_per_row_divisor),
            ) / u64::from(stride_bytes_per_width_pixel),
        );
        max_probe_width =
            round_down_u64(max_probe_width, u64::from(aggregated_size_alignment_width));
        assert!(max_probe_width <= u64::from(u32::MAX));

        let min_probe_height = u64::from(aggregated_image_constraints.min_size.unwrap().height)
            .next_multiple_of(u64::from(aggregated_size_alignment_height));
        assert!(min_probe_height <= u64::from(u32::MAX));
        // we have no min_bytes_per_row, so we use bytes_per_row_divisor here because it does also
        // act as a min_bytes_per_row in a sense, and this can avoid the probe space being a lot
        // larger than needed
        let mut max_probe_height = (buffer_settings_size_bytes
            / u64::from(aggregated_bytes_per_row_divisor))
            + (2 * u64::from(block_height));
        assert!(max_probe_height <= u64::from(u32::MAX));
        max_probe_height = max_probe_height.min(u64::from(max_size_height));
        max_probe_height =
            round_down_u64(max_probe_height, u64::from(aggregated_size_alignment_height));

        for _ in 0..INNER_TRIES_PER_OUTER_TRY {
            if probe_count.is_multiple_of(100_000) {
                println!(
                    "probe_count: {probe_count} delta_ms: {}",
                    (zx::MonotonicInstant::get() - begin_time).into_millis()
                );
            }
            probe_count += 1;

            // The goal is to find an image size that fits in buffer_settings_size_bytes but when
            // aligned up to blocks, doesn't fit in with_blocks_bytes. Unlike
            // `padded_size_from_block_size` which is meant to find an upper bound for
            // with_blocks_bytes quickly, this is a brute force approach to hopefully notice any
            // cases that `padded_size_from_block_size` didn't account for, in terms of both size
            // returned and in terms of potential `padded_size_from_block_size` crashes or
            // sanitizer issues.

            // These dimensions don't necessarily fit within buffer_settings_size_bytes. We're just
            // sampling random (somewhat-constrained) image sizes where the distribution overlaps
            // the sizes that can fit in buffer_settings_size_bytes.
            let probe_width = prng
                .random_range(min_probe_width as u32..=max_probe_width as u32)
                .next_multiple_of(aggregated_size_alignment_width);
            let probe_height = prng
                .random_range(min_probe_height as u32..=max_probe_height as u32)
                .next_multiple_of(aggregated_size_alignment_height);
            let probe_size = fmath::SizeU { width: probe_width, height: probe_height };

            debug_assert!(probe_width >= aggregated_image_constraints.min_size.unwrap().width);
            debug_assert!(probe_height >= aggregated_image_constraints.min_size.unwrap().height);
            debug_assert!(probe_width <= aggregated_image_constraints.max_size.unwrap().width);
            debug_assert!(probe_height <= aggregated_image_constraints.max_size.unwrap().height);
            debug_assert!(probe_width.is_multiple_of(aggregated_size_alignment_width));
            debug_assert!(probe_height.is_multiple_of(aggregated_size_alignment_height));
            debug_assert!(
                (u64::from(probe_width) * u64::from(stride_bytes_per_width_pixel))
                    .next_multiple_of(u64::from(aggregated_bytes_per_row_divisor))
                    <= u64::from(aggregated_max_bytes_per_row)
            );
            let non_aligned_image_format = match constraints_to_image_format(
                &aggregated_image_constraints,
                probe_width,
                probe_height,
            ) {
                Ok(fmt) => fmt,
                Err(err) => {
                    result_counts.probe_image_constraints_to_format_non_aligned_failed_count += 1;
                    print_unexpected_failure_params(
                        &image_constraints,
                        "non_aligned_image_format_result.is_err()",
                        Some(probe_size),
                    );
                    if result_counts.probe_image_constraints_to_format_non_aligned_failed_count
                        >= COLLECT_UNEXPECTED_EXAMPLES_COUNT
                    {
                        panic!("constraints_to_image_format failed: {err:?}");
                    }
                    continue;
                }
            };

            let non_aligned_size_bytes =
                image_size(&non_aligned_image_format).expect("non_aligned image_size");
            if non_aligned_size_bytes > buffer_settings_size_bytes {
                // This is expected to happen a lot in this test and it's fine.
                //
                // This probe is already bigger than buffer_settings_size_bytes so the required VMO
                // space returned from `padded_size_from_block_size` accounting for blocks is not
                // required to be large enough to hold the aligned_image_format below. This will
                // happen more than 50% of the time, which is worth it to keep the probing simple
                // for this test. We intentionally don't have a max pixel area heuristic for the
                // probing nor any more sophisticated sampling distribution to focus near the
                // boundaries. Random numbers are our friend in this test.
                result_counts.probe_exceeds_buffer_settings_size_bytes_count += 1;
                continue;
            }

            let block_aligned_probe_width = probe_width.next_multiple_of(block_width);
            let block_aligned_probe_height = probe_height.next_multiple_of(block_height);

            debug_assert!(
                block_aligned_probe_width >= constraints_for_block_aligned.min_size.unwrap().width
            );
            debug_assert!(
                block_aligned_probe_height
                    >= constraints_for_block_aligned.min_size.unwrap().height
            );
            debug_assert!(constraints_for_block_aligned.max_size.is_none());
            debug_assert!(constraints_for_block_aligned.max_bytes_per_row.is_none());
            debug_assert!(constraints_for_block_aligned.size_alignment.is_none());
            let aligned_image_format = match constraints_to_image_format(
                &constraints_for_block_aligned,
                block_aligned_probe_width,
                block_aligned_probe_height,
            ) {
                Ok(fmt) => fmt,
                Err(err) => {
                    result_counts.probe_image_constraints_to_format_aligned_failed_count += 1;
                    print_unexpected_failure_params(
                        &image_constraints,
                        "probe_image_constraints_to_format_aligned_failed",
                        Some(probe_size),
                    );
                    if result_counts.probe_image_constraints_to_format_aligned_failed_count
                        >= COLLECT_UNEXPECTED_EXAMPLES_COUNT
                    {
                        panic!("constraints_to_image_format failed: {err:?}");
                    }
                    continue;
                }
            };

            let aligned_size_bytes = image_size(&aligned_image_format).expect("aligned image_size");
            if aligned_size_bytes > with_blocks_bytes {
                // finding this error case is the main point of this test
                result_counts.probe_image_with_blocks_bytes_too_low += 1;
                print_unexpected_failure_params(
                    &image_constraints,
                    "padded_size_from_block_size returned too-low size in bytes (test will FAIL)",
                    Some(probe_size),
                );
                println!(
                    "aligned_size_bytes: 0x{aligned_size_bytes:x} \
                     with_blocks_bytes: 0x{with_blocks_bytes:x}"
                );
                println!(
                    "stride_bytes_per_width_pixel: 0x{stride_bytes_per_width_pixel:x} \
                     {stride_bytes_per_width_pixel}"
                );
                println!("non_aligned_size_bytes: 0x{non_aligned_size_bytes:x}");
                println!("without_blocks_bytes:   0x{without_blocks_bytes:x}");
                println!("buffer_settings_size_bytes: 0x{buffer_settings_size_bytes:x}");
                // try to get a few examples per run output to stdout before failing the test, in
                // case a few examples help clarify why the examples fail
                if result_counts.probe_image_with_blocks_bytes_too_low
                    >= COLLECT_UNEXPECTED_EXAMPLES_COUNT
                {
                    // if we don't end up here, we'll fail at the end of the test because
                    // probe_image_with_blocks_bytes_too_low isn't 0
                    assert!(aligned_size_bytes <= with_blocks_bytes);
                }
                continue;
            }

            result_counts.probe_success_count += 1;
        }
    }

    // these stats don't account for potential unlucky scheduling etc; just here to make sure the
    // duration of the call isn't too high, since the whole point of the way it's implemented is to
    // avoid being expensive, aside from using checked math for everything (which is probably worth
    // it)
    println!(
        "probe_count: {probe_count} total_ms: {}",
        (zx::MonotonicInstant::get() - begin_time).into_millis()
    );

    // see example failing params printed to stdout; we may fail the test here, or we may fail when
    // the number of failing params examples hits COLLECT_UNEXPECTED_EXAMPLES_COUNT above; this is
    // the main failure this test is trying to find
    assert_eq!(0, result_counts.probe_image_with_blocks_bytes_too_low);

    // At least for now, any failure to allocate is a test failure, but we do some iterations before
    // failing here.
    assert_eq!(0, result_counts.failed_to_allocate);

    assert!(result_counts.probe_success_count > 0);
}

#[cfg_attr(test, test)]
pub(crate) fn size_alignment_zero_fails() {
    let _serial = serial_test_lock();

    const SIZE_ALIGNMENTS: &[fmath::SizeU] = &[
        // control shouldn't fail
        fmath::SizeU { width: 1, height: 1 },
        // 0 height should fail
        fmath::SizeU { width: 1, height: 0 },
        // 0 width should fail
        fmath::SizeU { width: 0, height: 1 },
    ];
    for &size_alignment in SIZE_ALIGNMENTS {
        let collection =
            make_single_participant_collection_v2().expect("make_single_participant_collection_v2");
        let set_constraints_result =
            collection.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                        pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                        min_size: Some(fmath::SizeU { width: 1, height: 1 }),
                        color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                        size_alignment: Some(size_alignment),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            });
        assert!(set_constraints_result.is_ok());
        let wait_result = collection.wait_for_all_buffers_allocated(INF);
        if size_alignment.width != 0 && size_alignment.height != 0 {
            assert!(matches!(wait_result, Ok(Ok(_))));
        } else {
            assert!(!matches!(wait_result, Ok(Ok(_))));
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn size_alignment_flows_to_min_size_and_min_bytes_per_row() {
    let _serial = serial_test_lock();

    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");
    let set_constraints_result =
        collection.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                min_buffer_count: Some(1),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    size_alignment: Some(fmath::SizeU { width: 16, height: 8 }),
                    // intentionally not setting min_size, so setting a required_max_size_list item
                    // so that something sets an image size != {0, 0}
                    required_max_size_list: Some(vec![fmath::SizeU { width: 32, height: 32 }]),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        });
    assert!(set_constraints_result.is_ok());
    let wait_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated");
    let allocated_image_constraints = wait_result
        .buffer_collection_info
        .unwrap()
        .settings
        .unwrap()
        .image_format_constraints
        .unwrap();
    let min_size = allocated_image_constraints.min_size.unwrap();
    assert_eq!(16, min_size.width);
    assert_eq!(8, min_size.height);
    assert_eq!(16 * 4, allocated_image_constraints.min_bytes_per_row.unwrap());
}

#[cfg_attr(test, test)]
pub(crate) fn tiled_and_te_image_size_overflow_fails_cleanly() {
    let _serial = serial_test_lock();

    const X_TILE_ROW_BYTES: u32 = 512;
    const PVRIC_16X4_ROW_BYTES: u32 = 64;
    const NEAR_MAX_HEIGHT: u32 = 0xFFFF_FFFE;

    struct Case {
        modifier: fimages2::PixelFormatModifier,
        min_size: fmath::SizeU,
        min_bytes_per_row: u32,
    }
    const CASES: &[Case] = &[
        // 64-row ARM transaction-elimination tile height alignment overflows u32.
        Case {
            modifier: fimages2::PixelFormatModifier::ArmLinearTe,
            min_size: fmath::SizeU { width: 1, height: NEAR_MAX_HEIGHT },
            min_bytes_per_row: 4,
        },
        // 8-row Intel X-tile height alignment overflows u32.
        Case {
            modifier: fimages2::PixelFormatModifier::IntelI915XTiled,
            min_size: fmath::SizeU { width: 1, height: NEAR_MAX_HEIGHT },
            min_bytes_per_row: X_TILE_ROW_BYTES,
        },
        // Intel 32-bit width_in_tiles * height_in_tiles * 4096 overflows u32 while
        // width * height == 2^30 <= u32::MAX.
        Case {
            modifier: fimages2::PixelFormatModifier::IntelI915XTiled,
            min_size: fmath::SizeU { width: 32768, height: 32768 },
            min_bytes_per_row: 32768 * 4,
        },
        // 4-row PVRIC 16x4 tile height alignment overflows u32.
        Case {
            modifier: fimages2::PixelFormatModifier::PvrFbcdc16X4V14,
            min_size: fmath::SizeU { width: 1, height: NEAR_MAX_HEIGHT },
            min_bytes_per_row: PVRIC_16X4_ROW_BYTES,
        },
    ];

    for (i, test_case) in CASES.iter().enumerate() {
        let collection =
            make_single_participant_collection_v2().expect("make_single_participant_collection_v2");
        let set_constraints_result =
            collection.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                        pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                        pixel_format_modifier: Some(test_case.modifier),
                        min_size: Some(test_case.min_size),
                        min_bytes_per_row: Some(test_case.min_bytes_per_row),
                        color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            });
        assert!(set_constraints_result.is_ok());
        let wait_result = collection.wait_for_all_buffers_allocated(INF);
        assert!(
            !matches!(wait_result, Ok(Ok(_))),
            "case {i}: modifier=0x{:x} min_size={{{}, {}}} min_bytes_per_row={}",
            test_case.modifier.into_primitive(),
            test_case.min_size.width,
            test_case.min_size.height,
            test_case.min_bytes_per_row,
        );
    }

    // Verify the sysmem server remained alive rather than panicking inside image_size.
    let alive_token = create_initial_token_v2();
    assert!(alive_token.sync(INF).is_ok());
}

#[cfg_attr(test, test)]
pub(crate) fn aggregated_incompatible_image_format_pruned_falls_back() {
    let _serial = serial_test_lock();

    struct Case {
        formats: &'static [fimages2::PixelFormat],
        consumer_max_bytes_per_row: u32,
        expect_ok: bool,
    }
    const CASES: &[Case] = &[
        // At width 100, R8G8B8A8 needs 400 bytes/row (> 300) and is pruned during aggregated
        // sanitization, while B8G8R8 needs 300 bytes/row (<= 300) and succeeds.
        Case {
            formats: &[fimages2::PixelFormat::R8G8B8A8, fimages2::PixelFormat::B8G8R8],
            consumer_max_bytes_per_row: 300,
            expect_ok: true,
        },
        // Reversed order exercises pruning at final index 1 after index 0 already succeeded.
        Case {
            formats: &[fimages2::PixelFormat::B8G8R8, fimages2::PixelFormat::R8G8B8A8],
            consumer_max_bytes_per_row: 300,
            expect_ok: true,
        },
        // Both formats eliminated (2 -> 0) fails allocation cleanly.
        Case {
            formats: &[fimages2::PixelFormat::R8G8B8A8, fimages2::PixelFormat::B8G8R8],
            consumer_max_bytes_per_row: 299,
            expect_ok: false,
        },
    ];

    for (i, test_case) in CASES.iter().enumerate() {
        let parent_token = create_initial_token_v2();
        let child_token = create_token_under_token_v2(&parent_token);
        let producer = convert_token_to_collection_v2(parent_token);
        let consumer = convert_token_to_collection_v2(child_token);

        {
            let ifc_list = test_case
                .formats
                .iter()
                .map(|&pixel_format| fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(pixel_format),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                    min_size: Some(fmath::SizeU { width: 100, height: 64 }),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    ..Default::default()
                })
                .collect();
            assert!(
                producer
                    .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                        constraints: Some(fsysmem2::BufferCollectionConstraints {
                            usage: Some(fsysmem2::BufferUsage {
                                cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
                                ..Default::default()
                            }),
                            min_buffer_count: Some(1),
                            image_format_constraints: Some(ifc_list),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .is_ok()
            );
        }

        {
            let ifc_list = test_case
                .formats
                .iter()
                .map(|&pixel_format| fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(pixel_format),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                    max_bytes_per_row: Some(test_case.consumer_max_bytes_per_row),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    ..Default::default()
                })
                .collect();
            assert!(
                consumer
                    .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                        constraints: Some(fsysmem2::BufferCollectionConstraints {
                            usage: Some(fsysmem2::BufferUsage {
                                cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN),
                                ..Default::default()
                            }),
                            min_buffer_count: Some(1),
                            image_format_constraints: Some(ifc_list),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .is_ok()
            );
        }

        let producer_wait = producer.wait_for_all_buffers_allocated(INF);
        let consumer_wait = consumer.wait_for_all_buffers_allocated(INF);
        assert_eq!(test_case.expect_ok, matches!(&producer_wait, Ok(Ok(_))), "case {i}");
        assert_eq!(test_case.expect_ok, matches!(&consumer_wait, Ok(Ok(_))), "case {i}");
        if test_case.expect_ok {
            let producer_resp = producer_wait.unwrap().unwrap();
            let info = producer_resp.buffer_collection_info.expect("buffer_collection_info");
            let settings = info.settings.expect("settings");
            let allocated_ifc =
                settings.image_format_constraints.expect("image_format_constraints");
            assert_eq!(Some(fimages2::PixelFormat::B8G8R8), allocated_ifc.pixel_format, "case {i}");
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn tiled_max_bytes_per_row_below_format_requirement_fails() {
    let _serial = serial_test_lock();

    const X_TILE_ROW_BYTES: u32 = 512;
    const Y_TILE_ROW_BYTES: u32 = 128;
    const PVRIC_16X4_ROW_BYTES: u32 = 64;
    const AFBC_16X16_ROW_BYTES: u32 = 64;
    const AFBC_TILED_HEADER_16X16_ROW_BYTES: u32 = 512;

    struct Case {
        modifier: fimages2::PixelFormatModifier,
        min_size: fmath::SizeU,
        max_bytes_per_row: u32,
        expect_ok: bool,
        pixel_format: fimages2::PixelFormat,
        color_space: fimages2::ColorSpace,
        required_max_size: Option<fmath::SizeU>,
        required_max_size_list: &'static [fmath::SizeU],
        expected_max_bytes_per_row: Option<u32>,
        expected_min_bytes_per_row: Option<u32>,
        expected_size_bytes: Option<u64>,
    }

    impl Case {
        const fn rgba(
            modifier: fimages2::PixelFormatModifier,
            min_size: fmath::SizeU,
            max_bytes_per_row: u32,
            expect_ok: bool,
        ) -> Self {
            Self {
                modifier,
                min_size,
                max_bytes_per_row,
                expect_ok,
                pixel_format: fimages2::PixelFormat::R8G8B8A8,
                color_space: fimages2::ColorSpace::Srgb,
                required_max_size: None,
                required_max_size_list: &[],
                expected_max_bytes_per_row: None,
                expected_min_bytes_per_row: None,
                expected_size_bytes: None,
            }
        }
    }

    const CASES: &[Case] = &[
        Case::rgba(
            fimages2::PixelFormatModifier::IntelI915XTiled,
            fmath::SizeU { width: 1, height: 1 },
            X_TILE_ROW_BYTES - 1,
            false,
        ),
        Case::rgba(
            fimages2::PixelFormatModifier::IntelI915XTiled,
            fmath::SizeU { width: 1, height: 1 },
            X_TILE_ROW_BYTES,
            true,
        ),
        // 200 * 4 = 800 rounds up to 1024 > max_bytes_per_row (512).
        Case::rgba(
            fimages2::PixelFormatModifier::IntelI915XTiled,
            fmath::SizeU { width: 200, height: 1 },
            X_TILE_ROW_BYTES,
            false,
        ),
        Case::rgba(
            fimages2::PixelFormatModifier::PvrFbcdc16X4V14,
            fmath::SizeU { width: 1, height: 1 },
            PVRIC_16X4_ROW_BYTES - 1,
            false,
        ),
        Case::rgba(
            fimages2::PixelFormatModifier::PvrFbcdc16X4V14,
            fmath::SizeU { width: 1, height: 1 },
            PVRIC_16X4_ROW_BYTES,
            true,
        ),
        Case::rgba(
            fimages2::PixelFormatModifier::ArmAfbc16X16,
            fmath::SizeU { width: 1, height: 1 },
            AFBC_16X16_ROW_BYTES - 1,
            false,
        ),
        Case::rgba(
            fimages2::PixelFormatModifier::ArmAfbc16X16,
            fmath::SizeU { width: 1, height: 1 },
            AFBC_16X16_ROW_BYTES,
            true,
        ),
        Case::rgba(
            fimages2::PixelFormatModifier::ArmAfbc16X16SplitBlockSparseYuvTiledHeader,
            fmath::SizeU { width: 1, height: 1 },
            AFBC_TILED_HEADER_16X16_ROW_BYTES - 1,
            false,
        ),
        Case::rgba(
            fimages2::PixelFormatModifier::ArmAfbc16X16SplitBlockSparseYuvTiledHeader,
            fmath::SizeU { width: 1, height: 1 },
            AFBC_TILED_HEADER_16X16_ROW_BYTES,
            true,
        ),
        // required_max_size_list width 200 needs 2 X-tiles (1024 bytes) > max_bytes_per_row (512).
        Case {
            required_max_size_list: &[fmath::SizeU { width: 200, height: 64 }],
            ..Case::rgba(
                fimages2::PixelFormatModifier::IntelI915XTiled,
                fmath::SizeU { width: 1, height: 1 },
                X_TILE_ROW_BYTES,
                false,
            )
        },
        // Deprecated required_max_size width 200 also fails sanitization when > max_bytes_per_row.
        Case {
            required_max_size: Some(fmath::SizeU { width: 200, height: 64 }),
            ..Case::rgba(
                fimages2::PixelFormatModifier::IntelI915XTiled,
                fmath::SizeU { width: 1, height: 1 },
                X_TILE_ROW_BYTES,
                false,
            )
        },
        // required_max_size_list width < min_size.width is valid in sysmem and clamps to min_size.
        Case {
            required_max_size_list: &[fmath::SizeU { width: 64, height: 64 }],
            ..Case::rgba(
                fimages2::PixelFormatModifier::IntelI915XTiled,
                fmath::SizeU { width: 128, height: 64 },
                X_TILE_ROW_BYTES,
                true,
            )
        },
        // Finite max_bytes_per_row (700) rounds down to a multiple of bytes_per_row_divisor (512).
        Case {
            expected_max_bytes_per_row: Some(X_TILE_ROW_BYTES),
            ..Case::rgba(
                fimages2::PixelFormatModifier::IntelI915XTiled,
                fmath::SizeU { width: 1, height: 1 },
                700,
                true,
            )
        },
        // Multi-plane NV12 + Intel Y-tiling requires 128-byte tile row alignment.
        Case {
            modifier: fimages2::PixelFormatModifier::IntelI915YTiled,
            min_size: fmath::SizeU { width: 2, height: 2 },
            max_bytes_per_row: Y_TILE_ROW_BYTES - 1,
            expect_ok: false,
            pixel_format: fimages2::PixelFormat::Nv12,
            color_space: fimages2::ColorSpace::Rec709,
            required_max_size: None,
            required_max_size_list: &[],
            expected_max_bytes_per_row: None,
            expected_min_bytes_per_row: None,
            expected_size_bytes: None,
        },
        Case {
            modifier: fimages2::PixelFormatModifier::IntelI915YTiled,
            min_size: fmath::SizeU { width: 2, height: 2 },
            max_bytes_per_row: Y_TILE_ROW_BYTES,
            expect_ok: true,
            pixel_format: fimages2::PixelFormat::Nv12,
            color_space: fimages2::ColorSpace::Rec709,
            required_max_size: None,
            required_max_size_list: &[],
            expected_max_bytes_per_row: None,
            expected_min_bytes_per_row: None,
            expected_size_bytes: None,
        },
        // GOOGLE_GOLDFISH_OPTIMAL uses linear minimum row bytes and image size for RGBA and NV12.
        Case::rgba(
            fimages2::PixelFormatModifier::GoogleGoldfishOptimal,
            fmath::SizeU { width: 100, height: 64 },
            399,
            false,
        ),
        Case {
            required_max_size_list: &[fmath::SizeU { width: 200, height: 64 }],
            ..Case::rgba(
                fimages2::PixelFormatModifier::GoogleGoldfishOptimal,
                fmath::SizeU { width: 100, height: 64 },
                400,
                false,
            )
        },
        Case {
            expected_min_bytes_per_row: Some(400),
            expected_size_bytes: Some(400 * 64),
            ..Case::rgba(
                fimages2::PixelFormatModifier::GoogleGoldfishOptimal,
                fmath::SizeU { width: 100, height: 64 },
                400,
                true,
            )
        },
        Case {
            pixel_format: fimages2::PixelFormat::Nv12,
            color_space: fimages2::ColorSpace::Rec709,
            ..Case::rgba(
                fimages2::PixelFormatModifier::GoogleGoldfishOptimal,
                fmath::SizeU { width: 64, height: 64 },
                63,
                false,
            )
        },
        Case {
            pixel_format: fimages2::PixelFormat::Nv12,
            color_space: fimages2::ColorSpace::Rec709,
            required_max_size_list: &[fmath::SizeU { width: 128, height: 64 }],
            ..Case::rgba(
                fimages2::PixelFormatModifier::GoogleGoldfishOptimal,
                fmath::SizeU { width: 64, height: 64 },
                64,
                false,
            )
        },
        Case {
            pixel_format: fimages2::PixelFormat::Nv12,
            color_space: fimages2::ColorSpace::Rec709,
            expected_min_bytes_per_row: Some(64),
            expected_size_bytes: Some(64 * 64 * 3 / 2),
            ..Case::rgba(
                fimages2::PixelFormatModifier::GoogleGoldfishOptimal,
                fmath::SizeU { width: 64, height: 64 },
                64,
                true,
            )
        },
    ];

    for (i, test_case) in CASES.iter().enumerate() {
        let collection =
            make_single_participant_collection_v2().expect("make_single_participant_collection_v2");
        let mut image_constraints = fsysmem2::ImageFormatConstraints {
            pixel_format: Some(test_case.pixel_format),
            pixel_format_modifier: Some(test_case.modifier),
            min_size: Some(test_case.min_size),
            max_bytes_per_row: Some(test_case.max_bytes_per_row),
            color_spaces: Some(vec![test_case.color_space]),
            required_max_size: test_case.required_max_size,
            ..Default::default()
        };
        if !test_case.required_max_size_list.is_empty() {
            image_constraints.required_max_size_list =
                Some(test_case.required_max_size_list.to_vec());
        }

        let set_constraints_result =
            collection.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    image_format_constraints: Some(vec![image_constraints]),
                    ..Default::default()
                }),
                ..Default::default()
            });
        assert!(set_constraints_result.is_ok(), "case {i}");
        let wait_result = collection.wait_for_all_buffers_allocated(INF);
        assert_eq!(
            test_case.expect_ok,
            matches!(&wait_result, Ok(Ok(_))),
            "case {i}: format={} modifier=0x{:x} min_size={{{}, {}}} max_bytes_per_row={}",
            test_case.pixel_format.into_primitive(),
            test_case.modifier.into_primitive(),
            test_case.min_size.width,
            test_case.min_size.height,
            test_case.max_bytes_per_row,
        );
        if test_case.expect_ok
            && (test_case.expected_max_bytes_per_row.is_some()
                || test_case.expected_min_bytes_per_row.is_some()
                || test_case.expected_size_bytes.is_some())
        {
            let wait_response = wait_result.unwrap().unwrap();
            let info = wait_response
                .buffer_collection_info
                .unwrap_or_else(|| panic!("case {i}: missing buffer_collection_info"));
            let settings = info.settings.unwrap_or_else(|| panic!("case {i}: missing settings"));
            if test_case.expected_max_bytes_per_row.is_some()
                || test_case.expected_min_bytes_per_row.is_some()
            {
                let allocated_ifc = settings
                    .image_format_constraints
                    .unwrap_or_else(|| panic!("case {i}: missing image_format_constraints"));
                if let Some(expected_max_bytes_per_row) = test_case.expected_max_bytes_per_row {
                    assert_eq!(
                        Some(expected_max_bytes_per_row),
                        allocated_ifc.max_bytes_per_row,
                        "case {i}"
                    );
                }
                if let Some(expected_min_bytes_per_row) = test_case.expected_min_bytes_per_row {
                    assert_eq!(
                        Some(expected_min_bytes_per_row),
                        allocated_ifc.min_bytes_per_row,
                        "case {i}"
                    );
                }
            }
            if let Some(expected_size_bytes) = test_case.expected_size_bytes {
                let buffer_settings = settings
                    .buffer_settings
                    .unwrap_or_else(|| panic!("case {i}: missing buffer_settings"));
                assert_eq!(Some(expected_size_bytes), buffer_settings.size_bytes, "case {i}");
            }
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn tiled_required_max_size_and_bytes_per_row_divisor_lcm() {
    let _serial = serial_test_lock();

    const CLIENT_DIVISOR: u32 = 96;
    // lcm(96, 512) == 1536 (3 X-tiles wide).
    const EXPECTED_LCM_DIVISOR: u32 = 1536;
    const REQUIRED_WIDTH: u32 = 400;
    const REQUIRED_HEIGHT: u32 = 64;
    // 400 * 4 = 1600 bytes rounds up to 2 * 1536 = 3072 bytes.
    const EXPECTED_REQUIRED_ROW_BYTES: u32 = 2 * EXPECTED_LCM_DIVISOR;

    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");
    let set_constraints_result =
        collection.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                min_buffer_count: Some(1),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::IntelI915XTiled),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    bytes_per_row_divisor: Some(CLIENT_DIVISOR),
                    required_max_size_list: Some(vec![fmath::SizeU {
                        width: REQUIRED_WIDTH,
                        height: REQUIRED_HEIGHT,
                    }]),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        });
    assert!(set_constraints_result.is_ok());
    let wait_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated");

    let info = wait_result.buffer_collection_info.expect("buffer_collection_info");
    let settings = info.settings.expect("settings");
    let allocated_image_constraints =
        settings.image_format_constraints.expect("image_format_constraints");
    assert_eq!(Some(EXPECTED_LCM_DIVISOR), allocated_image_constraints.bytes_per_row_divisor);
    assert_eq!(Some(EXPECTED_LCM_DIVISOR), allocated_image_constraints.min_bytes_per_row);
    assert_eq!(Some(u32::MAX), allocated_image_constraints.max_bytes_per_row);

    let format =
        constraints_to_image_format(&allocated_image_constraints, REQUIRED_WIDTH, REQUIRED_HEIGHT)
            .expect("constraints_to_image_format");
    assert_eq!(Some(EXPECTED_REQUIRED_ROW_BYTES), format.bytes_per_row);
    let buffer_settings = settings.buffer_settings.expect("buffer_settings");
    assert_eq!(
        image_size(&format).expect("image_size"),
        buffer_settings.size_bytes.expect("size_bytes")
    );
}

#[cfg_attr(test, test)]
pub(crate) fn tiled_incompatible_max_bytes_per_row_falls_back_to_linear() {
    let _serial = serial_test_lock();

    struct Scenario {
        producer_modifiers: &'static [fimages2::PixelFormatModifier],
        producer_min_size: fmath::SizeU,
        producer_required_max_size_list: &'static [fmath::SizeU],
        consumer_modifiers: &'static [fimages2::PixelFormatModifier],
        consumer_max_bytes_per_row: u32,
    }
    const SCENARIOS: &[Scenario] = &[
        // 1. Producer offers [X-tiled, Linear] with min_size {200, 64} (X-tiled needs 1024 > 800;
        // Linear needs 800 <= 800).
        Scenario {
            producer_modifiers: &[
                fimages2::PixelFormatModifier::IntelI915XTiled,
                fimages2::PixelFormatModifier::Linear,
            ],
            producer_min_size: fmath::SizeU { width: 200, height: 64 },
            producer_required_max_size_list: &[],
            consumer_modifiers: &[
                fimages2::PixelFormatModifier::IntelI915XTiled,
                fimages2::PixelFormatModifier::Linear,
            ],
            consumer_max_bytes_per_row: 800,
        },
        // 2. Reversed order [Linear, X-tiled]: X-tiled fails at final index 1 after Linear at
        // index 0 already succeeded.
        Scenario {
            producer_modifiers: &[
                fimages2::PixelFormatModifier::Linear,
                fimages2::PixelFormatModifier::IntelI915XTiled,
            ],
            producer_min_size: fmath::SizeU { width: 200, height: 64 },
            producer_required_max_size_list: &[],
            consumer_modifiers: &[
                fimages2::PixelFormatModifier::Linear,
                fimages2::PixelFormatModifier::IntelI915XTiled,
            ],
            consumer_max_bytes_per_row: 800,
        },
        // 3. Producer offers [X-tiled, Linear] with min_size {64, 64}; consumer uses DoNotCare
        // modifier with max_bytes_per_row = 511 (< 512 X-tile divisor, >= 256 Linear row bytes).
        Scenario {
            producer_modifiers: &[
                fimages2::PixelFormatModifier::IntelI915XTiled,
                fimages2::PixelFormatModifier::Linear,
            ],
            producer_min_size: fmath::SizeU { width: 64, height: 64 },
            producer_required_max_size_list: &[],
            consumer_modifiers: &[fimages2::PixelFormatModifier::DoNotCare],
            consumer_max_bytes_per_row: 511,
        },
        // 4. Producer offers [X-tiled, Linear] with min_size {1, 1} and required_max_size_list
        // [{200, 64}]; consumer sets max_bytes_per_row = 800 -> X-tiled pruned via
        // required_max_size check during aggregated sanitization, falling back to Linear.
        Scenario {
            producer_modifiers: &[
                fimages2::PixelFormatModifier::IntelI915XTiled,
                fimages2::PixelFormatModifier::Linear,
            ],
            producer_min_size: fmath::SizeU { width: 1, height: 1 },
            producer_required_max_size_list: &[fmath::SizeU { width: 200, height: 64 }],
            consumer_modifiers: &[
                fimages2::PixelFormatModifier::IntelI915XTiled,
                fimages2::PixelFormatModifier::Linear,
            ],
            consumer_max_bytes_per_row: 800,
        },
    ];

    for (i, scenario) in SCENARIOS.iter().enumerate() {
        let parent_token = create_initial_token_v2();
        let child_token = create_token_under_token_v2(&parent_token);
        let producer = convert_token_to_collection_v2(parent_token);
        let consumer = convert_token_to_collection_v2(child_token);

        {
            let ifc_list = scenario
                .producer_modifiers
                .iter()
                .map(|&modifier| {
                    let mut ifc = fsysmem2::ImageFormatConstraints {
                        pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                        pixel_format_modifier: Some(modifier),
                        min_size: Some(scenario.producer_min_size),
                        color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                        ..Default::default()
                    };
                    if !scenario.producer_required_max_size_list.is_empty() {
                        ifc.required_max_size_list =
                            Some(scenario.producer_required_max_size_list.to_vec());
                    }
                    ifc
                })
                .collect();
            assert!(
                producer
                    .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                        constraints: Some(fsysmem2::BufferCollectionConstraints {
                            usage: Some(fsysmem2::BufferUsage {
                                cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
                                ..Default::default()
                            }),
                            min_buffer_count: Some(1),
                            image_format_constraints: Some(ifc_list),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .is_ok(),
                "scenario {i}"
            );
        }

        {
            let ifc_list = scenario
                .consumer_modifiers
                .iter()
                .map(|&modifier| fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    pixel_format_modifier: Some(modifier),
                    max_bytes_per_row: Some(scenario.consumer_max_bytes_per_row),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    ..Default::default()
                })
                .collect();
            assert!(
                consumer
                    .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                        constraints: Some(fsysmem2::BufferCollectionConstraints {
                            usage: Some(fsysmem2::BufferUsage {
                                cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN),
                                ..Default::default()
                            }),
                            min_buffer_count: Some(1),
                            image_format_constraints: Some(ifc_list),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .is_ok(),
                "scenario {i}"
            );
        }

        let producer_wait = producer
            .wait_for_all_buffers_allocated(INF)
            .unwrap_or_else(|e| panic!("scenario {i}: producer FIDL error {e:?}"))
            .unwrap_or_else(|e| panic!("scenario {i}: producer domain error {e:?}"));
        let _consumer_wait = consumer
            .wait_for_all_buffers_allocated(INF)
            .unwrap_or_else(|e| panic!("scenario {i}: consumer FIDL error {e:?}"))
            .unwrap_or_else(|e| panic!("scenario {i}: consumer domain error {e:?}"));
        let info = producer_wait
            .buffer_collection_info
            .unwrap_or_else(|| panic!("scenario {i}: missing buffer_collection_info"));
        let settings = info.settings.unwrap_or_else(|| panic!("scenario {i}: missing settings"));
        let allocated_ifc = settings
            .image_format_constraints
            .unwrap_or_else(|| panic!("scenario {i}: missing image_format_constraints"));
        assert_eq!(
            Some(fimages2::PixelFormatModifier::Linear),
            allocated_ifc.pixel_format_modifier,
            "scenario {i}"
        );
    }
}

#[cfg_attr(test, test)]
#[cfg_attr(
    test,
    ignore = "too likely to cause an OOM which would be treated as a flake; run manually"
)]
pub(crate) fn fail_allocate_vmo_mid_allocate() {
    let _serial = serial_test_lock();

    // 1 GiB cap for now.
    const MAX_TOTAL_SIZE_BYTES_PER_COLLECTION: u64 = 1024 * 1024 * 1024;
    // 256 MiB cap for now.
    const MAX_SIZE_BYTES_PER_BUFFER: u64 = 256 * 1024 * 1024;
    let max_buffer_count = (MAX_TOTAL_SIZE_BYTES_PER_COLLECTION / MAX_SIZE_BYTES_PER_BUFFER)
        .min(u64::from(fsysmem2::MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS))
        as u32;

    let mut keep_vmos: Vec<zx::Vmo> = Vec::new();

    loop {
        let parent_token = create_initial_token_v2();
        let child_token = create_token_under_token_v2(&parent_token);
        let parent_collection = convert_token_to_collection_v2(parent_token);
        let child_collection = convert_token_to_collection_v2(child_token);
        set_specific_constraints_v2(
            &parent_collection,
            MAX_SIZE_BYTES_PER_BUFFER,
            max_buffer_count,
            true,
        );
        set_specific_constraints_v2(&child_collection, MAX_SIZE_BYTES_PER_BUFFER, 0, true);
        let Ok(Ok(wait_result)) = parent_collection.wait_for_all_buffers_allocated(INF) else {
            break;
        };
        let info = wait_result.buffer_collection_info.unwrap();
        for vmo_buffer in info.buffers.unwrap() {
            keep_vmos.push(vmo_buffer.vmo.unwrap());
        }
    }

    let alive_token = create_initial_token_v2();
    assert!(alive_token.sync(INF).is_ok());
}

#[cfg(not(test))]
pub(crate) const BOOTFS_TESTS: &[sysmem_test_common::BootfsTest] = sysmem_test_common::bootfs_tests![
    pixel_format_modifier_do_not_care,
    pixel_format_modifier_no_usage_default_do_not_care,
    pixel_format_modifier_pixel_format_do_not_care_but_constrain_pixel_format_modifier,
    pixel_format_modifier_pixel_format_do_not_care_implies_modifier_default_do_not_care,
    pixel_format_modifier_specific_pixel_format_with_usage_defaults_to_linear,
    pixel_format_modifier_specific_pixel_format_without_usage_defaults_to_modifier_do_not_care,
    vector_pixel_format_and_modifier,
    vector_pixel_format_and_modifier_single_entry,
    vector_pixel_format_and_modifier_no_pixel_format_fails,
    vector_pixel_format_and_modifier_multiple_in_vector,
    pixel_format_and_modifier_separate_duplicated_format_fails,
    pixel_format_and_modifier_together_duplicated_format_fails,
    pixel_format_do_not_care_combined_with_pixel_format_modifier_do_not_care,
    redundant_more_picky_pixel_format_fails,
    redundant_more_picky_pixel_format_modifier_fails,
    redundant_more_picky_format_fails,
    implied_non_supported_format_does_not_force_failure,
    implied_non_supported_colorspace_does_not_force_failure,
    combineable_formats_from_single_participant_fails,
    duplicate_sync_rights_attenuation_mask_zero_fails,
    buffer_collection_token_group_create_child_zero_attenuation_mask_fails,
    buffer_collection_token_group_create_children_zero_attenuation_mask_fails,
    buffer_collection_token_group_release_before_all_children_present_fails,
    heap_conflict_moves_to_next_group_child,
    require_bytes_per_row_at_pixel_boundary,
    wait_for_all_buffers_allocated_error,
    allocate_r8g8b8x8_deprecated,
    allocate_b8g8r8x8_deprecated,
    allocate_r8g8b8x8,
    allocate_b8g8r8x8,
    v1_connect_to_v2_allocator,
    is_alpha_present_field,
    attach_node_tracking,
    attach_node_tracking_with_orphaned_node,
    attach_node_tracking_count_limit,
    page_for_pad_for_block_size_is_provided,
    page_for_pad_beyond_image_size_bytes_is_provided,
    pad_for_block_size_mini_stress,
    size_alignment_zero_fails,
    size_alignment_flows_to_min_size_and_min_bytes_per_row,
    tiled_and_te_image_size_overflow_fails_cleanly,
    aggregated_incompatible_image_format_pruned_falls_back,
    tiled_max_bytes_per_row_below_format_requirement_fails,
    tiled_required_max_size_and_bytes_per_row_divisor_lcm,
    tiled_incompatible_max_bytes_per_row_falls_back_to_linear,
    fail_allocate_vmo_mid_allocate[ignored],
];
