// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::helpers::{
    CollectionV2, INF, TokenV2, attach_token_raw_mask_v2, connect_to_sysmem_service_v2,
    convert_token_to_collection_v2, create_clients_v2, create_initial_token_v2,
    create_token_under_token_v2, equal_buffer_collection_info,
    make_single_participant_collection_v2, set_default_collection_name_v2,
    set_specific_constraints_v2, verify_connectivity_v2,
};
use bind_fuchsia_sysmem_heap as sysmem_heap;
use fidl::endpoints::{ClientEnd, SynchronousProxy as _, create_endpoints};
use fidl_fuchsia_images2 as fimages2;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_sysmem2 as fsysmem2;
use rand::RngExt as _;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use sysmem_test_common::{get_related_koid, nanosleep_duration, serial_test_lock};

#[cfg_attr(test, test)]
pub(crate) fn service_connection_v2() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");
    verify_connectivity_v2(&allocator).expect("verify_connectivity_v2");
}

#[cfg_attr(test, test)]
pub(crate) fn verify_buffer_collection_token_v2() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");

    let (token_client, token_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token = TokenV2::new(token_client.into_channel());

    allocator
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");

    let (token2_client, token2_server) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token2 = TokenV2::new(token2_client.into_channel());

    token
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(token2_server),
            ..Default::default()
        })
        .expect("token Duplicate");

    let (not_token_client, _not_token_server) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();

    token.sync(INF).expect("token Sync");
    token2.sync(INF).expect("token2 Sync");

    let validate_result_1 = allocator
        .validate_buffer_collection_token(
            &fsysmem2::AllocatorValidateBufferCollectionTokenRequest {
                token_server_koid: Some(
                    get_related_koid(token.as_channel().as_handle_ref()).raw_koid(),
                ),
                ..Default::default()
            },
            INF,
        )
        .expect("ValidateBufferCollectionToken 1");
    assert_eq!(validate_result_1.is_known, Some(true));

    let validate_result_2 = allocator
        .validate_buffer_collection_token(
            &fsysmem2::AllocatorValidateBufferCollectionTokenRequest {
                token_server_koid: Some(
                    get_related_koid(token2.as_channel().as_handle_ref()).raw_koid(),
                ),
                ..Default::default()
            },
            INF,
        )
        .expect("ValidateBufferCollectionToken 2");
    assert_eq!(validate_result_2.is_known, Some(true));

    let validate_result_not_known = allocator
        .validate_buffer_collection_token(
            &fsysmem2::AllocatorValidateBufferCollectionTokenRequest {
                token_server_koid: Some(
                    get_related_koid(not_token_client.channel().as_handle_ref()).raw_koid(),
                ),
                ..Default::default()
            },
            INF,
        )
        .expect("ValidateBufferCollectionToken not_token");
    assert_eq!(validate_result_not_known.is_known, Some(false));
}

#[cfg_attr(test, test)]
pub(crate) fn token_one_participant_no_image_constraints_v2() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(3),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(64 * 1024),
            max_size_bytes: Some(128 * 1024),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    debug_assert!(
        constraints.buffer_memory_constraints.as_ref().unwrap().permitted_heaps.is_none()
    );
    debug_assert!(constraints.image_format_constraints.is_none());

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let allocation_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");

    let buffer_collection_info =
        allocation_result.buffer_collection_info.expect("buffer_collection_info");
    let buffers = buffer_collection_info.buffers.as_ref().expect("buffers");
    assert_eq!(buffers.len(), 3);
    let settings = buffer_collection_info.settings.as_ref().expect("settings");
    let buffer_settings = settings.buffer_settings.as_ref().expect("buffer_settings");
    assert_eq!(buffer_settings.size_bytes, Some(64 * 1024));
    assert_eq!(buffer_settings.is_physically_contiguous, Some(false));
    assert_eq!(buffer_settings.is_secure, Some(false));
    assert_eq!(buffer_settings.coherency_domain, Some(fsysmem2::CoherencyDomain::Cpu));
    assert!(settings.image_format_constraints.is_none());

    for buffer in buffers {
        let vmo = buffer.vmo.as_ref().expect("buffer vmo");
        assert!(!vmo.is_invalid());
        let size_bytes = vmo.get_size().expect("vmo get_size");
        assert_eq!(size_bytes, 64 * 1024);
    }
}

#[cfg_attr(test, test)]
pub(crate) fn token_one_participant_colorspace_ranking_v2() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(64 * 1024),
            max_size_bytes: Some(128 * 1024),
            cpu_domain_supported: Some(true),
            ..Default::default()
        }),
        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::Nv12),
            color_spaces: Some(vec![
                fimages2::ColorSpace::Rec601Pal,
                fimages2::ColorSpace::Rec601PalFullRange,
                fimages2::ColorSpace::Rec709,
            ]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    let allocation_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");

    let buffer_collection_info =
        allocation_result.buffer_collection_info.expect("buffer_collection_info");
    let buffers = buffer_collection_info.buffers.as_ref().expect("buffers");
    assert_eq!(buffers.len(), 1);
    let settings = buffer_collection_info.settings.as_ref().expect("settings");
    let ifc = settings.image_format_constraints.as_ref().expect("image_format_constraints");
    assert_eq!(ifc.pixel_format, Some(fimages2::PixelFormat::Nv12));
    let color_spaces = ifc.color_spaces.as_ref().expect("color_spaces");
    assert_eq!(color_spaces.len(), 1);
    assert_eq!(color_spaces[0], fimages2::ColorSpace::Rec709);
}

#[cfg_attr(test, test)]
pub(crate) fn attach_lifetime_tracking_v2() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    collection.sync(INF).expect("collection Sync");

    const NUM_BUFFERS: u32 = 3;
    const NUM_EVENTPAIRS: u32 = NUM_BUFFERS + 3;
    let mut clients = Vec::with_capacity(NUM_EVENTPAIRS as usize);
    for i in 0..NUM_EVENTPAIRS {
        let (client_ep, server_ep) = zx::EventPair::create();
        collection
            .attach_lifetime_tracking(fsysmem2::BufferCollectionAttachLifetimeTrackingRequest {
                server_end: Some(server_ep),
                buffers_remaining: Some(i),
                ..Default::default()
            })
            .expect("AttachLifetimeTracking");
        clients.push(client_ep);
    }

    nanosleep_duration(zx::MonotonicDuration::from_millis(500));

    for client_ep in &clients {
        let wait_result = client_ep
            .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST);
        match wait_result {
            zx::WaitResult::TimedOut(pending_signals) => {
                // Buffers are not allocated yet, so lifetime tracking is pending, since we don't
                // yet know how many buffers there will be.
                assert!(!pending_signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
            }
            other => panic!("expected TimedOut before allocation, got: {other:?}"),
        }
    }

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(NUM_BUFFERS),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(64 * 1024),
            max_size_bytes: Some(128 * 1024),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    debug_assert!(
        constraints.buffer_memory_constraints.as_ref().unwrap().permitted_heaps.is_none()
    );
    debug_assert!(constraints.image_format_constraints.is_none());
    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    // Enough time to typically notice if server accidentally closes server 0..NUM_EVENTPAIRS-1.
    nanosleep_duration(zx::MonotonicDuration::from_millis(200));

    // Now that we've set constraints, allocation can happen, and ZX_EVENTPAIR_PEER_CLOSED should be
    // seen for eventpair(s) >= NUM_BUFFERS.
    for (i, client_ep) in clients.iter().enumerate() {
        let i = i as u32;
        let deadline = if i >= NUM_BUFFERS { INF } else { zx::MonotonicInstant::INFINITE_PAST };
        match client_ep.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, deadline) {
            zx::WaitResult::Ok(pending_signals) => {
                assert!(i >= NUM_BUFFERS);
                assert!(pending_signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
            }
            zx::WaitResult::TimedOut(pending_signals) => {
                assert!(i < NUM_BUFFERS);
                assert!(!pending_signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
            }
            other => panic!("unexpected wait_one result for i={i}: {other:?}"),
        }
    }

    let wait_for_buffers_allocated_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");
    let mut info =
        wait_for_buffers_allocated_result.buffer_collection_info.expect("buffer_collection_info");
    assert_eq!(info.buffers.as_ref().expect("buffers").len(), NUM_BUFFERS as usize);

    // ZX_EVENTPAIR_PEER_CLOSED should be seen for eventpair(s) >= NUM_BUFFERS.
    for (i, client_ep) in clients.iter().enumerate() {
        let i = i as u32;
        let deadline = if i >= NUM_BUFFERS { INF } else { zx::MonotonicInstant::INFINITE_PAST };
        match client_ep.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, deadline) {
            zx::WaitResult::Ok(pending_signals) => {
                assert!(i >= NUM_BUFFERS);
                assert!(pending_signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
            }
            zx::WaitResult::TimedOut(pending_signals) => {
                assert!(i < NUM_BUFFERS);
                assert!(!pending_signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
            }
            other => panic!("unexpected wait_one result for i={i}: {other:?}"),
        }
    }

    let (attached_token_client, attached_token_server) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let collection = attach_token_raw_mask_v2(collection, u32::MAX, attached_token_server);
    collection.sync(INF).expect("collection Sync after AttachToken");

    let (attached_collection_client, attached_collection_server) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let attached_collection = CollectionV2::new(attached_collection_client.into_channel());

    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(attached_token_client),
            buffer_collection_request: Some(attached_collection_server),
            ..Default::default()
        })
        .expect("BindSharedCollection attached");
    attached_collection.sync(INF).expect("attached_collection Sync");

    let (attached_lifetime_client, attached_lifetime_server) = zx::EventPair::create();
    // With a buffers_remaining of 0, normally this would require 0 buffers remaining in the
    // LogicalBufferCollection to close attached_lifetime_server, but because we're about to force
    // logical allocation failure, it'll close as soon as we hit logical allocation failure for the
    // attached token. The logical allocation failure of the attached token doesn't impact
    // collection in any way.
    attached_collection
        .attach_lifetime_tracking(fsysmem2::BufferCollectionAttachLifetimeTrackingRequest {
            server_end: Some(attached_lifetime_server),
            buffers_remaining: Some(0),
            ..Default::default()
        })
        .expect("attached_collection AttachLifetimeTracking");
    let attached_constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        // We won't be able to logically allocate, because original allocation didn't make room for
        // this buffer.
        min_buffer_count_for_camping: Some(1),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(64 * 1024),
            max_size_bytes: Some(128 * 1024),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    debug_assert!(
        attached_constraints.buffer_memory_constraints.as_ref().unwrap().permitted_heaps.is_none()
    );
    debug_assert!(attached_constraints.image_format_constraints.is_none());
    attached_collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(attached_constraints),
            ..Default::default()
        })
        .expect("attached_collection SetConstraints");
    let attached_pending_signals = attached_lifetime_client
        .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, INF)
        .to_result()
        .expect("attached_lifetime_client wait_one");
    assert!(attached_pending_signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));

    drop(collection);

    // ZX_EVENTPAIR_PEER_CLOSED should be seen for eventpair(s) >= NUM_BUFFERS.
    for (i, client_ep) in clients.iter().enumerate() {
        let i = i as u32;
        let deadline = if i >= NUM_BUFFERS { INF } else { zx::MonotonicInstant::INFINITE_PAST };
        match client_ep.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, deadline) {
            zx::WaitResult::Ok(pending_signals) => {
                assert!(i >= NUM_BUFFERS);
                assert!(pending_signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
            }
            zx::WaitResult::TimedOut(pending_signals) => {
                assert!(i < NUM_BUFFERS);
                assert!(!pending_signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
            }
            other => panic!("unexpected wait_one result for i={i}: {other:?}"),
        }
    }

    for j in 0..NUM_BUFFERS {
        info.buffers.as_mut().expect("buffers")[j as usize].vmo = None;
        let threshold = NUM_BUFFERS - (j + 1);
        for (i, client_ep) in clients.iter().take(NUM_BUFFERS as usize).enumerate() {
            let i = i as u32;
            let deadline = if i >= threshold { INF } else { zx::MonotonicInstant::INFINITE_PAST };
            match client_ep.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, deadline) {
                zx::WaitResult::Ok(pending_signals) => {
                    assert!(i >= threshold);
                    assert!(pending_signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
                }
                zx::WaitResult::TimedOut(pending_signals) => {
                    assert!(i < threshold);
                    assert!(!pending_signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
                }
                other => panic!("unexpected wait_one result for j={j}, i={i}: {other:?}"),
            }
        }
    }

    drop(attached_collection);
}

#[cfg_attr(test, test)]
pub(crate) fn token_one_participant_with_image_constraints_v2() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(3),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            // This min_size_bytes is intentionally too small to hold the min_size width and
            // height in NV12 format.
            min_size_bytes: Some(64 * 1024),
            max_size_bytes: Some(128 * 1024),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            ..Default::default()
        }),
        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::Nv12),
            color_spaces: Some(vec![fimages2::ColorSpace::Rec709]),
            // The min dimensions intentionally imply a min size that's larger than
            // buffer_memory_constraints.min_size_bytes.
            min_size: Some(fmath::SizeU { width: 256, height: 256 }),
            max_size: Some(fmath::SizeU { width: u32::MAX, height: u32::MAX }),
            min_bytes_per_row: Some(256),
            max_bytes_per_row: Some(u32::MAX),
            max_width_times_height: Some(u32::MAX as u64),
            size_alignment: Some(fmath::SizeU { width: 2, height: 2 }),
            bytes_per_row_divisor: Some(2),
            start_offset_divisor: Some(2),
            display_rect_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            ..Default::default()
        }]),
        ..Default::default()
    };
    debug_assert!(
        constraints.buffer_memory_constraints.as_ref().unwrap().permitted_heaps.is_none()
    );

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let allocation_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");

    let buffer_collection_info =
        allocation_result.buffer_collection_info.expect("buffer_collection_info");
    let buffers = buffer_collection_info.buffers.as_ref().expect("buffers");
    assert_eq!(buffers.len(), 3);
    // The size should be sufficient for the whole NV12 frame, not just min_size_bytes.
    let settings = buffer_collection_info.settings.as_ref().expect("settings");
    let buffer_settings = settings.buffer_settings.as_ref().expect("buffer_settings");
    let settings_size_bytes = buffer_settings.size_bytes.expect("size_bytes");
    assert_eq!(settings_size_bytes, 64 * 1024 * 3 / 2);
    assert_eq!(buffer_settings.is_physically_contiguous, Some(false));
    assert_eq!(buffer_settings.is_secure, Some(false));
    assert_eq!(buffer_settings.coherency_domain, Some(fsysmem2::CoherencyDomain::Cpu));
    // We specified image_format_constraints so the result must also have
    // image_format_constraints.
    assert!(settings.image_format_constraints.is_some());

    for buffer in buffers {
        let vmo = buffer.vmo.as_ref().expect("buffer vmo");
        assert!(!vmo.is_invalid());
        let size_bytes = vmo.get_size().expect("vmo get_size");
        // The portion of the VMO the client can use is large enough to hold the min image size,
        // despite the min buffer size being smaller.
        assert!(settings_size_bytes >= 64 * 1024 * 3 / 2);
        // The vmo has room for the nominal size of the portion of the VMO the client can use.
        assert!(
            buffer.vmo_usable_start.expect("vmo_usable_start") + settings_size_bytes <= size_bytes
        );
    }
}

#[cfg_attr(test, test)]
pub(crate) fn min_buffer_count_v2() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(3),
        min_buffer_count: Some(5),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(64 * 1024),
            max_size_bytes: Some(128 * 1024),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    debug_assert!(
        constraints.buffer_memory_constraints.as_ref().unwrap().permitted_heaps.is_none()
    );
    debug_assert!(constraints.image_format_constraints.is_none());

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let allocation_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");
    let buffers = allocation_result
        .buffer_collection_info
        .as_ref()
        .expect("buffer_collection_info")
        .buffers
        .as_ref()
        .expect("buffers");
    assert_eq!(buffers.len(), 5);
}

#[cfg_attr(test, test)]
pub(crate) fn buffer_name_v2() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    const SYSMEM_NAME: &str = "abcdefghijkl\0mnopqrstuvwxyz";
    const LOW_PRIO_NAME: &str = "low_pri";

    // Override default set in make_single_participant_collection_v2.
    collection
        .set_name(&fsysmem2::NodeSetNameRequest {
            name: Some(SYSMEM_NAME.to_string()),
            priority: Some(2_000_000),
            ..Default::default()
        })
        .expect("SetName high priority");

    collection
        .set_name(&fsysmem2::NodeSetNameRequest {
            name: Some(LOW_PRIO_NAME.to_string()),
            priority: Some(0),
            ..Default::default()
        })
        .expect("SetName low priority");

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count: Some(1),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(4 * 1024),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    debug_assert!(
        constraints.buffer_memory_constraints.as_ref().unwrap().permitted_heaps.is_none()
    );
    debug_assert!(constraints.image_format_constraints.is_none());

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let allocation_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");

    let buffers = allocation_result
        .buffer_collection_info
        .as_ref()
        .expect("buffer_collection_info")
        .buffers
        .as_ref()
        .expect("buffers");
    assert_eq!(buffers.len(), 1);
    let vmo = buffers[0].vmo.as_ref().expect("buffer 0 vmo");
    let mut vmo_name = [0xAAu8; zx::sys::ZX_MAX_NAME_LEN];
    // SAFETY: `vmo` is a valid VMO handle and `vmo_name` is a writable buffer of size
    // `ZX_MAX_NAME_LEN`, matching `ZX_PROP_NAME`.
    let status = unsafe {
        zx::sys::zx_object_get_property(
            vmo.raw_handle(),
            zx::sys::ZX_PROP_NAME,
            vmo_name.as_mut_ptr(),
            vmo_name.len(),
        )
    };
    zx::Status::ok(status).expect("zx_object_get_property ZX_PROP_NAME");

    let nul_pos = vmo_name.iter().position(|&b| b == 0).expect("NUL-terminated VMO name");
    let vmo_name_str = std::str::from_utf8(&vmo_name[..nul_pos]).expect("UTF-8 VMO name");
    // Should be equal up to the first null, plus an index
    assert_eq!(vmo_name_str, "abcdefghijkl:0");
    assert_eq!(vmo_name[zx::sys::ZX_MAX_NAME_LEN - 1], 0);
}

#[cfg_attr(test, test)]
pub(crate) fn no_token_v2() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");
    let (collection_client_end, collection_server_end) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection = CollectionV2::new(collection_client_end.into_channel());

    allocator
        .allocate_non_shared_collection(fsysmem2::AllocatorAllocateNonSharedCollectionRequest {
            collection_request: Some(collection_server_end),
            ..Default::default()
        })
        .expect("AllocateNonSharedCollection");

    set_default_collection_name_v2(&collection, "");

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            // Ask for display usage to encourage using the ram coherency domain.
            display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(3),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(64 * 1024),
            max_size_bytes: Some(128 * 1024),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(true),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    debug_assert!(
        constraints.buffer_memory_constraints.as_ref().unwrap().permitted_heaps.is_none()
    );
    debug_assert!(constraints.image_format_constraints.is_none());

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let allocation_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");

    let buffer_collection_info =
        allocation_result.buffer_collection_info.expect("buffer_collection_info");
    let buffers = buffer_collection_info.buffers.as_ref().expect("buffers");
    assert_eq!(buffers.len(), 3);
    let settings = buffer_collection_info.settings.as_ref().expect("settings");
    let buffer_settings = settings.buffer_settings.as_ref().expect("buffer_settings");
    assert_eq!(buffer_settings.size_bytes, Some(64 * 1024));
    assert_eq!(buffer_settings.is_physically_contiguous, Some(false));
    assert_eq!(buffer_settings.is_secure, Some(false));
    assert_eq!(buffer_settings.coherency_domain, Some(fsysmem2::CoherencyDomain::Ram));
    assert!(settings.image_format_constraints.is_none());

    for buffer in buffers {
        let vmo = buffer.vmo.as_ref().expect("buffer vmo");
        assert!(!vmo.is_invalid());
        let size_bytes = vmo.get_size().expect("vmo get_size");
        assert_eq!(size_bytes, 64 * 1024);
    }
}

#[cfg_attr(test, test)]
pub(crate) fn no_sync_v2() {
    let _serial = serial_test_lock();
    let allocator_1 = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token_1 = TokenV2::new(token_client_1.into_channel());

    allocator_1
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server_1),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");

    allocator_1
        .set_debug_client_info(&fsysmem2::AllocatorSetDebugClientInfoRequest {
            name: Some("TestAllocator".to_string()),
            id: Some(1),
            ..Default::default()
        })
        .expect("allocator SetDebugClientInfo");

    token_1
        .set_debug_client_info(&fsysmem2::NodeSetDebugClientInfoRequest {
            name: Some("TestClient".to_string()),
            id: Some(2),
            ..Default::default()
        })
        .expect("token_1 SetDebugClientInfo");

    // Make another token so we can bind it and set a name on the collection.
    let _collection_3 = {
        let (token_client_3, token_server_3) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let (collection_client_3, collection_server_3) =
            create_endpoints::<fsysmem2::BufferCollectionMarker>();

        token_1
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(token_server_3),
                ..Default::default()
            })
            .expect("token_1 Duplicate 3");
        token_1.sync(INF).expect("token_1 Sync");

        allocator_1
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(token_client_3),
                buffer_collection_request: Some(collection_server_3),
                ..Default::default()
            })
            .expect("BindSharedCollection 3");

        let collection_3 = CollectionV2::new(collection_client_3.into_channel());
        collection_3
            .set_name(&fsysmem2::NodeSetNameRequest {
                priority: Some(1),
                name: Some("TestCollection".to_string()),
                ..Default::default()
            })
            .expect("collection_3 SetName");
        collection_3
    };

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token_2 = TokenV2::new(token_client_2.into_channel());

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_1 = CollectionV2::new(collection_client_1.into_channel());

    token_2
        .set_debug_client_info(&fsysmem2::NodeSetDebugClientInfoRequest {
            name: Some("TestClient2".to_string()),
            id: Some(3),
            ..Default::default()
        })
        .expect("token_2 SetDebugClientInfo");

    // Release to prevent Sync on token_1 from failing later due to LogicalBufferCollection
    // failure caused by the token handle closing.
    token_2.release().expect("token_2 Release");

    allocator_1
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(ClientEnd::new(token_2.into_channel())),
            buffer_collection_request: Some(collection_server_1),
            ..Default::default()
        })
        .expect("BindSharedCollection 2");

    // Duplicate has not been sent (or received) so this should fail.
    let sync_result = collection_1.sync(INF);
    assert!(
        matches!(
            sync_result,
            Err(fidl::Error::ClientChannelClosed { epitaph, .. }) if epitaph.is_peer_closed()
        ),
        "expected PEER_CLOSED from collection_1.sync(), got: {sync_result:?}"
    );

    // The duplicate/sync should print out an error message but succeed.
    token_1
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(token_server_2),
            ..Default::default()
        })
        .expect("token_1 Duplicate 2");
    token_1.sync(INF).expect("token_1 Sync after Duplicate 2");
}

#[cfg_attr(test, test)]
pub(crate) fn multiple_participants_v2() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token_1 = TokenV2::new(token_client_1.into_channel());

    // Client 1 creates a token and new LogicalBufferCollection using
    // AllocateSharedCollection().
    allocator
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server_1),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();

    // Client 1 duplicates its token and gives the duplicate to client 2 (this
    // test is single proc, so both clients are coming from this client
    // process - normally the two clients would be in separate processes with
    // token_client_2 transferred to another participant).
    token_1
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(token_server_2),
            ..Default::default()
        })
        .expect("token_1 Duplicate 2");

    let (token_client_3, token_server_3) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();

    // Client 3 is used to test a participant that doesn't set any constraints
    // and only wants a notification that the allocation is done.
    token_1
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(token_server_3),
            ..Default::default()
        })
        .expect("token_1 Duplicate 3");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_1 = CollectionV2::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(ClientEnd::new(token_1.into_channel())),
            buffer_collection_request: Some(collection_server_1),
            ..Default::default()
        })
        .expect("BindSharedCollection 1");

    set_default_collection_name_v2(&collection_1, "");

    let constraints_1 = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(3),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            // This min_size_bytes is intentionally too small to hold the min_size width and
            // height in NV12 format.
            min_size_bytes: Some(64 * 1024),
            // Allow a max that's just large enough to accommodate the size implied
            // by the min frame size and PixelFormat.
            max_size_bytes: Some((512 * 512) * 3 / 2),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            ..Default::default()
        }),
        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::Nv12),
            color_spaces: Some(vec![fimages2::ColorSpace::Rec709]),
            // The min dimensions intentionally imply a min size that's larger than
            // buffer_memory_constraints.min_size_bytes.
            min_size: Some(fmath::SizeU { width: 256, height: 256 }),
            max_size: Some(fmath::SizeU { width: u32::MAX, height: u32::MAX }),
            min_bytes_per_row: Some(256),
            max_bytes_per_row: Some(u32::MAX),
            max_width_times_height: Some(u32::MAX as u64),
            size_alignment: Some(fmath::SizeU { width: 2, height: 2 }),
            bytes_per_row_divisor: Some(2),
            start_offset_divisor: Some(2),
            display_rect_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            ..Default::default()
        }]),
        ..Default::default()
    };
    debug_assert!(
        constraints_1.buffer_memory_constraints.as_ref().unwrap().permitted_heaps.is_none()
    );

    // Start with constraints_2 a copy of constraints_1.
    let mut constraints_2 = constraints_1.clone();
    // Modify constraints_2 to require double the width and height.
    constraints_2.image_format_constraints.as_mut().unwrap()[0].min_size =
        Some(fmath::SizeU { width: 512, height: 512 });

    collection_1
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_1),
            ..Default::default()
        })
        .expect("collection_1 SetConstraints");

    // Client 2 connects to sysmem separately.
    let allocator_2 = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2 2");

    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_2 = CollectionV2::new(collection_client_2.into_channel());

    // Just because we can, perform this sync as late as possible, just before
    // the BindSharedCollection() via allocator_2. Without this Sync(),
    // the BindSharedCollection() might arrive at the server before the
    // Duplicate() that delivered the server end of token_client_2 to sysmem,
    // which would cause sysmem to not recognize the token.
    collection_1.sync(INF).expect("collection_1 Sync");

    // Exercise repeated FIDL round-trip churn on `collection_1` while its constraints are held
    // before the remaining participants bind and set constraints.
    const CHURN_COUNT: u32 = 256 * 2;
    for _ in 0..CHURN_COUNT {
        collection_1.sync(INF).expect("collection_1 churn Sync");
    }

    assert!(!token_client_2.channel().is_invalid());
    allocator_2
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(token_client_2),
            buffer_collection_request: Some(collection_server_2),
            ..Default::default()
        })
        .expect("BindSharedCollection 2");

    let (collection_client_3, collection_server_3) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_3 = CollectionV2::new(collection_client_3.into_channel());

    assert!(!token_client_3.channel().is_invalid());
    allocator_2
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(token_client_3),
            buffer_collection_request: Some(collection_server_3),
            ..Default::default()
        })
        .expect("BindSharedCollection 3");

    collection_3
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints::default()),
            ..Default::default()
        })
        .expect("collection_3 SetConstraints");

    // Not all constraints have been input, so the buffers haven't been
    // allocated yet.
    let check_result_1 =
        collection_1.check_all_buffers_allocated(INF).expect("check_all_buffers_allocated 1 FIDL");
    assert_eq!(check_result_1, Err(fsysmem2::Error::Pending));
    let check_result_2 =
        collection_2.check_all_buffers_allocated(INF).expect("check_all_buffers_allocated 2 FIDL");
    assert_eq!(check_result_2, Err(fsysmem2::Error::Pending));

    collection_2
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_2),
            ..Default::default()
        })
        .expect("collection_2 SetConstraints");

    // Only after both participants (both clients) have SetConstraints() will
    // the allocation be successful.

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let allocate_result_1 = collection_1
        .wait_for_all_buffers_allocated(INF)
        .expect("collection_1 WaitForAllBuffersAllocated FIDL")
        .expect("collection_1 WaitForAllBuffersAllocated domain");

    assert_eq!(
        collection_1.check_all_buffers_allocated(INF).expect("check_allocated 1 FIDL"),
        Ok(())
    );
    assert_eq!(
        collection_2.check_all_buffers_allocated(INF).expect("check_allocated 2 FIDL"),
        Ok(())
    );

    let allocate_result_2 = collection_2
        .wait_for_all_buffers_allocated(INF)
        .expect("collection_2 WaitForAllBuffersAllocated FIDL")
        .expect("collection_2 WaitForAllBuffersAllocated domain");

    let allocate_result_3 = collection_3
        .wait_for_all_buffers_allocated(INF)
        .expect("collection_3 WaitForAllBuffersAllocated FIDL")
        .expect("collection_3 WaitForAllBuffersAllocated domain");

    // buffer_collection_info_1 and buffer_collection_info_2 should be exactly
    // equal except their non-zero handle values, which should be different. We
    // verify the handle values then check that the structs are exactly the same
    // with handle values cleared out.
    let mut buffer_collection_info_1 =
        allocate_result_1.buffer_collection_info.expect("buffer_collection_info_1");
    let mut buffer_collection_info_2 =
        allocate_result_2.buffer_collection_info.expect("buffer_collection_info_2");
    let buffer_collection_info_3 =
        allocate_result_3.buffer_collection_info.expect("buffer_collection_info_3");

    {
        let bufs_1 = buffer_collection_info_1.buffers.as_ref().expect("buffers 1");
        let bufs_2 = buffer_collection_info_2.buffers.as_ref().expect("buffers 2");
        let bufs_3 = buffer_collection_info_3.buffers.as_ref().expect("buffers 3");
        assert_eq!(bufs_1.len(), bufs_2.len());
        assert_eq!(bufs_1.len(), bufs_3.len());

        for ((b1, b2), b3) in bufs_1.iter().zip(bufs_2.iter()).zip(bufs_3.iter()) {
            assert_eq!(b1.vmo.is_some(), b2.vmo.is_some());
            if let (Some(v1), Some(v2)) = (&b1.vmo, &b2.vmo) {
                assert!(!v1.is_invalid());
                assert!(!v2.is_invalid());
                // The handle values must be different.
                assert_ne!(v1.raw_handle(), v2.raw_handle());
                // For now, the koid(s) are expected to be equal. This is not a
                // fundamental check, in that sysmem could legitimately change in
                // future to vend separate child VMOs (of the same portion of a
                // non-copy-on-write parent VMO) to the two participants and that
                // would still be potentially valid overall.
                let koid_1 = v1.koid().expect("v1 koid");
                let koid_2 = v2.koid().expect("v2 koid");
                assert_eq!(koid_1, koid_2);
            }

            // Buffer collection 3 passed empty constraints to SetConstraints(), so we get no VMOs.
            assert!(b3.vmo.is_none());
        }
    }

    // Verify that buffer_collection_info_1 paid attention to constraints_2, and
    // that buffer_collection_info_2 makes sense.

    // Because each specified min_buffer_count_for_camping 3, and each
    // participant camping count adds together since they camp independently.
    assert_eq!(buffer_collection_info_1.buffers.as_ref().expect("buffers 1").len(), 6);
    let settings_1 = buffer_collection_info_1.settings.as_ref().expect("settings 1");
    let buf_settings_1 = settings_1.buffer_settings.as_ref().expect("buffer_settings 1");
    let settings_1_size_bytes = buf_settings_1.size_bytes.expect("size_bytes 1");
    // The size should be sufficient for the whole NV12 frame, not just
    // min_size_bytes. In other words, the portion of the VMO the client can
    // use is large enough to hold the min image size, despite the min buffer
    // size being smaller.
    assert!(settings_1_size_bytes >= (512 * 512) * 3 / 2);
    assert_eq!(buf_settings_1.is_physically_contiguous, Some(false));
    assert_eq!(buf_settings_1.is_secure, Some(false));
    // We specified image_format_constraints so the result must also have
    // image_format_constraints.
    assert!(settings_1.image_format_constraints.is_some());

    let settings_2_size_bytes = buffer_collection_info_2
        .settings
        .as_ref()
        .expect("settings 2")
        .buffer_settings
        .as_ref()
        .expect("buffer_settings 2")
        .size_bytes
        .expect("size_bytes 2");

    {
        let bufs_1 = buffer_collection_info_1.buffers.as_mut().expect("buffers 1");
        let bufs_2 = buffer_collection_info_2.buffers.as_mut().expect("buffers 2");
        assert_eq!(bufs_1.len(), bufs_2.len());
        for (b1, b2) in bufs_1.iter_mut().zip(bufs_2.iter_mut()) {
            let vmo1 = b1.vmo.as_ref().expect("vmo1");
            let vmo2 = b2.vmo.as_ref().expect("vmo2");
            assert!(!vmo1.is_invalid());
            assert!(!vmo2.is_invalid());

            let size_bytes_1 = vmo1.get_size().expect("vmo1 get_size");
            let size_bytes_2 = vmo2.get_size().expect("vmo2 get_size");

            // The vmo has room for the nominal size of the portion of the VMO
            // the client can use. These checks should pass even if sysmem were
            // to vend different child VMOs to the two participants.
            assert!(
                b1.vmo_usable_start.expect("vmo_usable_start 1") + settings_1_size_bytes
                    <= size_bytes_1
            );
            assert!(
                b2.vmo_usable_start.expect("vmo_usable_start 2") + settings_2_size_bytes
                    <= size_bytes_2
            );

            // Clear out vmos for compare below.
            b1.vmo = None;
            b2.vmo = None;
        }
    }

    // Check that buffer_collection_info_1 and buffer_collection_info_2 are
    // consistent.
    assert!(equal_buffer_collection_info(&buffer_collection_info_1, &buffer_collection_info_2));

    // Check that buffer_collection_info_1 and buffer_collection_info_3 are
    // consistent, except for the vmos.
    assert!(equal_buffer_collection_info(&buffer_collection_info_1, &buffer_collection_info_3));
}

#[cfg_attr(test, test)]
pub(crate) fn contiguous_and_non_contiguous_mix_v2() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token_1 = TokenV2::new(token_client_1.into_channel());

    allocator
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server_1),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    token_1
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(token_server_2),
            ..Default::default()
        })
        .expect("token_1 Duplicate");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_1 = CollectionV2::new(collection_client_1.into_channel());

    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(ClientEnd::new(token_1.into_channel())),
            buffer_collection_request: Some(collection_server_1),
            ..Default::default()
        })
        .expect("BindSharedCollection 1");

    set_default_collection_name_v2(&collection_1, "");

    // Client 1: physically_contiguous_required = false
    set_specific_constraints_v2(&collection_1, 4096, 1, false);

    // Client 2 connects.
    let allocator_2 = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2 2");
    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_2 = CollectionV2::new(collection_client_2.into_channel());

    collection_1.sync(INF).expect("collection_1 Sync");

    allocator_2
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(token_client_2),
            buffer_collection_request: Some(collection_server_2),
            ..Default::default()
        })
        .expect("BindSharedCollection 2");

    // Client 2: physically_contiguous_required = true
    set_specific_constraints_v2(&collection_2, 4096, 1, true);

    // Wait for allocation.
    let allocate_result_1 = collection_1
        .wait_for_all_buffers_allocated(INF)
        .expect("collection_1 WaitForAllBuffersAllocated FIDL")
        .expect("collection_1 WaitForAllBuffersAllocated domain");

    let _allocate_result_2 = collection_2
        .wait_for_all_buffers_allocated(INF)
        .expect("collection_2 WaitForAllBuffersAllocated FIDL")
        .expect("collection_2 WaitForAllBuffersAllocated domain");

    let settings = allocate_result_1
        .buffer_collection_info
        .as_ref()
        .expect("buffer_collection_info")
        .settings
        .as_ref()
        .expect("settings");
    let buffer_settings = settings.buffer_settings.as_ref().expect("buffer_settings");
    assert_eq!(buffer_settings.is_physically_contiguous, Some(true));
}

#[cfg_attr(test, test)]
pub(crate) fn complicated_format_modifiers_v2() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token_1 = TokenV2::new(token_client_1.into_channel());

    allocator
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server_1),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    token_1
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(token_server_2),
            ..Default::default()
        })
        .expect("token_1 Duplicate");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_1 = CollectionV2::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(ClientEnd::new(token_1.into_channel())),
            buffer_collection_request: Some(collection_server_1),
            ..Default::default()
        })
        .expect("BindSharedCollection 1");

    set_default_collection_name_v2(&collection_1, "");

    const FORMAT_MODIFIERS: [fimages2::PixelFormatModifier; 4] = [
        fimages2::PixelFormatModifier::Linear,
        fimages2::PixelFormatModifier::IntelI915XTiled,
        fimages2::PixelFormatModifier::ArmAfbc16X16SplitBlockSparseYuvTeTiledHeader,
        fimages2::PixelFormatModifier::ArmAfbc16X16Te,
    ];

    let image_format_constraints = FORMAT_MODIFIERS
        .iter()
        .enumerate()
        .map(|(i, &modifier)| fsysmem2::ImageFormatConstraints {
            pixel_format: Some(if i < 2 {
                fimages2::PixelFormat::R8G8B8A8
            } else {
                fimages2::PixelFormat::B8G8R8A8
            }),
            pixel_format_modifier: Some(modifier),
            color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
            ..Default::default()
        })
        .collect();

    let constraints_1 = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        image_format_constraints: Some(image_format_constraints),
        ..Default::default()
    };

    // Start with constraints_2 a copy of constraints_1.
    let mut constraints_2 = constraints_1.clone();
    for ifc in constraints_2.image_format_constraints.as_mut().unwrap() {
        // Modify constraints_2 to require nonzero image dimensions.
        ifc.required_max_size_list = Some(vec![fmath::SizeU { width: 512, height: 512 }]);
    }

    collection_1
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_1),
            ..Default::default()
        })
        .expect("collection_1 SetConstraints");

    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_2 = CollectionV2::new(collection_client_2.into_channel());

    collection_1.sync(INF).expect("collection_1 Sync");

    assert!(!token_client_2.channel().is_invalid());
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(token_client_2),
            buffer_collection_request: Some(collection_server_2),
            ..Default::default()
        })
        .expect("BindSharedCollection 2");

    collection_2
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_2),
            ..Default::default()
        })
        .expect("collection_2 SetConstraints");

    // Only after both participants (both clients) have SetConstraints() will
    // the allocation be successful.
    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    collection_1
        .wait_for_all_buffers_allocated(INF)
        .expect("collection_1 WaitForAllBuffersAllocated FIDL")
        .expect("collection_1 WaitForAllBuffersAllocated domain");
}

#[cfg_attr(test, test)]
pub(crate) fn multiple_participants_colorspace_ranking_v2() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token_1 = TokenV2::new(token_client_1.into_channel());

    allocator
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server_1),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    token_1
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(token_server_2),
            ..Default::default()
        })
        .expect("token_1 Duplicate");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_1 = CollectionV2::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(ClientEnd::new(token_1.into_channel())),
            buffer_collection_request: Some(collection_server_1),
            ..Default::default()
        })
        .expect("BindSharedCollection 1");

    set_default_collection_name_v2(&collection_1, "");

    let constraints_1 = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(64 * 1024),
            max_size_bytes: Some(128 * 1024),
            cpu_domain_supported: Some(true),
            ..Default::default()
        }),
        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::Nv12),
            color_spaces: Some(vec![
                fimages2::ColorSpace::Rec601Pal,
                fimages2::ColorSpace::Rec601PalFullRange,
                fimages2::ColorSpace::Rec709,
            ]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    // Start with constraints_2 a copy of constraints_1.
    let mut constraints_2 = constraints_1.clone();
    constraints_2.image_format_constraints.as_mut().unwrap()[0].color_spaces =
        Some(vec![fimages2::ColorSpace::Rec601PalFullRange, fimages2::ColorSpace::Rec709]);

    collection_1
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_1),
            ..Default::default()
        })
        .expect("collection_1 SetConstraints");

    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_2 = CollectionV2::new(collection_client_2.into_channel());

    collection_1.sync(INF).expect("collection_1 Sync");

    assert!(!token_client_2.channel().is_invalid());
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(token_client_2),
            buffer_collection_request: Some(collection_server_2),
            ..Default::default()
        })
        .expect("BindSharedCollection 2");

    collection_2
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_2),
            ..Default::default()
        })
        .expect("collection_2 SetConstraints");

    // Both collections should yield the same results.
    let check_allocation_results = |allocation_result: Result<
        fsysmem2::BufferCollectionWaitForAllBuffersAllocatedResult,
        fidl::Error,
    >| {
        let response = allocation_result
            .expect("WaitForAllBuffersAllocated FIDL")
            .expect("WaitForAllBuffersAllocated domain");
        let buffer_collection_info =
            response.buffer_collection_info.expect("buffer_collection_info");
        assert_eq!(buffer_collection_info.buffers.as_ref().expect("buffers").len(), 2);
        let ifc = buffer_collection_info
            .settings
            .as_ref()
            .expect("settings")
            .image_format_constraints
            .as_ref()
            .expect("image_format_constraints");
        assert_eq!(ifc.pixel_format, Some(fimages2::PixelFormat::Nv12));
        let color_spaces = ifc.color_spaces.as_ref().expect("color_spaces");
        assert_eq!(color_spaces.len(), 1);
        assert_eq!(color_spaces[0], fimages2::ColorSpace::Rec709);
    };

    check_allocation_results(collection_1.wait_for_all_buffers_allocated(INF));
    check_allocation_results(collection_2.wait_for_all_buffers_allocated(INF));
}

// Regression-avoidance test for https://fxbug.dev/42139125:
//  * One client with two NV12 ImageFormatConstraints, one with rec601, one with rec709
//  * One client with NV12 ImageFormatConstraints with rec709.
//  * Scrambled ordering of which constraints get processed first, but deterministically check each
//    client going first in the first couple iterations.
#[cfg_attr(test, test)]
pub(crate) fn multiple_participants_two_image_format_constraints_same_pixel_format_compatible_colorspaces_v2()
 {
    let _serial = serial_test_lock();
    // Multiple iterations to try to repro https://fxbug.dev/42139125, in case it comes back. This
    // should be at least 2 to check both orderings with two clients.
    let clean_failure_seen_count = AtomicU32::new(0);
    const CLEAN_FAILURE_SEEN_GOAL: u32 = 15;
    const MAX_ITERATIONS: u32 = 50;
    let mut iteration = 0u32;
    while iteration < MAX_ITERATIONS
        && clean_failure_seen_count.load(Ordering::SeqCst) < CLEAN_FAILURE_SEEN_GOAL
    {
        if iteration % 100 == 0 {
            println!(
                "starting iteration: {iteration} clean_failure_seen_count: {}",
                clean_failure_seen_count.load(Ordering::SeqCst)
            );
        }
        const NUM_CLIENTS: u32 = 2;
        let clients = create_clients_v2(NUM_CLIENTS);

        let build_constraints = |include_rec601: bool| -> fsysmem2::BufferCollectionConstraints {
            let mut image_format_constraints = Vec::with_capacity(1 + usize::from(include_rec601));
            if include_rec601 {
                image_format_constraints.push(fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::Nv12),
                    color_spaces: Some(vec![fimages2::ColorSpace::Rec601Ntsc]),
                    ..Default::default()
                });
            }
            image_format_constraints.push(fsysmem2::ImageFormatConstraints {
                pixel_format: Some(fimages2::PixelFormat::Nv12),
                color_spaces: Some(vec![fimages2::ColorSpace::Rec709]),
                ..Default::default()
            });
            let buffer_memory = fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(zx::system_get_page_size() as u64),
                cpu_domain_supported: Some(true),
                ..Default::default()
            };
            assert!(buffer_memory.max_size_bytes.is_none());
            fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
                    ..Default::default()
                }),
                min_buffer_count_for_camping: Some(1),
                buffer_memory_constraints: Some(buffer_memory),
                image_format_constraints: Some(image_format_constraints),
                ..Default::default()
            }
        };

        let ready_thread_count = AtomicU32::new(0);
        let step_0 = AtomicBool::new(false);
        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(NUM_CLIENTS as usize);
            for (which_client, client) in clients.into_iter().enumerate() {
                let ready_ref = &ready_thread_count;
                let step_0_ref = &step_0;
                let clean_count_ref = &clean_failure_seen_count;
                let constraints = build_constraints(which_client % 2 == 0);
                handles.push(s.spawn(move || {
                    let mut rng = rand::rng();
                    ready_ref.fetch_add(1, Ordering::SeqCst);
                    while !step_0_ref.load(Ordering::SeqCst) {
                        // spin-wait
                        std::hint::spin_loop();
                    }
                    // randomize the continuation timing
                    nanosleep_duration(zx::MonotonicDuration::from_micros(i64::from(
                        rng.random::<u32>() % 50,
                    )));
                    let set_constraints_result =
                        client.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                            constraints: Some(constraints),
                            ..Default::default()
                        });
                    if let Err(err) = set_constraints_result {
                        assert!(
                            matches!(
                                err,
                                fidl::Error::ClientChannelClosed { epitaph, .. }
                                    if epitaph.is_peer_closed()
                            ),
                            "unexpected SetConstraints error: {err:?}"
                        );
                        return;
                    }
                    // randomize the continuation timing
                    nanosleep_duration(zx::MonotonicDuration::from_micros(i64::from(
                        rng.random::<u32>() % 50,
                    )));
                    let wait_result = client.wait_for_all_buffers_allocated(INF);
                    match wait_result {
                        Ok(Ok(_)) => {
                            panic!("expected WaitForAllBuffersAllocated to fail");
                        }
                        Err(err) => {
                            assert!(
                                matches!(
                                    err,
                                    fidl::Error::ClientChannelClosed { epitaph, .. }
                                        if epitaph.is_peer_closed()
                                ),
                                "expected PEER_CLOSED framework error, got: {err:?}"
                            );
                        }
                        Ok(Err(domain_err)) => {
                            assert_eq!(domain_err, fsysmem2::Error::ConstraintsIntersectionEmpty);
                            clean_count_ref.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }));
            }

            while ready_thread_count.load(Ordering::SeqCst) != NUM_CLIENTS {
                // spin wait
                std::hint::spin_loop();
            }

            step_0.store(true, Ordering::SeqCst);

            for handle in handles {
                handle.join().expect("client thread panicked");
            }
        });

        iteration += 1;
    }

    println!(
        "iterations: {iteration} clean_failure_seen_count: {}",
        clean_failure_seen_count.load(Ordering::SeqCst)
    );
}

#[cfg_attr(test, test)]
pub(crate) fn duplicate_sync_v2() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token_1 = TokenV2::new(token_client_1.into_channel());

    allocator
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server_1),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");

    let duplicate_result = token_1
        .duplicate_sync(
            &fsysmem2::BufferCollectionTokenDuplicateSyncRequest {
                rights_attenuation_masks: Some(vec![zx::Rights::SAME_RIGHTS]),
                ..Default::default()
            },
            INF,
        )
        .expect("token_1 DuplicateSync");
    let mut tokens_1 = duplicate_result.tokens.expect("tokens 1");
    assert_eq!(tokens_1.len(), 1);
    let token_client_2 = tokens_1.remove(0);

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_1 = CollectionV2::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(ClientEnd::new(token_1.into_channel())),
            buffer_collection_request: Some(collection_server_1),
            ..Default::default()
        })
        .expect("BindSharedCollection 1");

    set_default_collection_name_v2(&collection_1, "");

    let constraints_1 = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(64 * 1024),
            cpu_domain_supported: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };

    // Start with constraints_2..4 copies of constraints_1.
    let constraints_2 = constraints_1.clone();
    let constraints_3 = constraints_1.clone();
    let constraints_4 = constraints_1.clone();

    collection_1
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_1),
            ..Default::default()
        })
        .expect("collection_1 SetConstraints");

    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_2 = CollectionV2::new(collection_client_2.into_channel());

    let token_2 = TokenV2::new(token_client_2.into_channel());
    // Remove write from last token
    let duplicate_result_2 = token_2
        .duplicate_sync(
            &fsysmem2::BufferCollectionTokenDuplicateSyncRequest {
                rights_attenuation_masks: Some(vec![
                    zx::Rights::SAME_RIGHTS,
                    zx::Rights::VMO_DEFAULT.difference(zx::Rights::WRITE),
                ]),
                ..Default::default()
            },
            INF,
        )
        .expect("token_2 DuplicateSync");
    let mut tokens_2 = duplicate_result_2.tokens.expect("tokens 2");
    assert_eq!(tokens_2.len(), 2);

    assert!(!token_2.as_channel().is_invalid());
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(ClientEnd::new(token_2.into_channel())),
            buffer_collection_request: Some(collection_server_2),
            ..Default::default()
        })
        .expect("BindSharedCollection 2");

    collection_2
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_2),
            ..Default::default()
        })
        .expect("collection_2 SetConstraints");

    let (collection_client_3, collection_server_3) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_3 = CollectionV2::new(collection_client_3.into_channel());

    let (collection_client_4, collection_server_4) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_4 = CollectionV2::new(collection_client_4.into_channel());

    let mut tokens_2_iter = tokens_2.drain(..);
    let token_client_3 = tokens_2_iter.next().unwrap();
    let token_client_4 = tokens_2_iter.next().unwrap();

    assert!(!token_client_3.channel().is_invalid());
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(token_client_3),
            buffer_collection_request: Some(collection_server_3),
            ..Default::default()
        })
        .expect("BindSharedCollection 3");

    assert!(!token_client_4.channel().is_invalid());
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(token_client_4),
            buffer_collection_request: Some(collection_server_4),
            ..Default::default()
        })
        .expect("BindSharedCollection 4");

    collection_3
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_3),
            ..Default::default()
        })
        .expect("collection_3 SetConstraints");

    collection_4
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_4),
            ..Default::default()
        })
        .expect("collection_4 SetConstraints");

    // Only after all participants have SetConstraints() will
    // the allocation be successful.
    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let _allocate_result_1 = collection_1
        .wait_for_all_buffers_allocated(INF)
        .expect("collection_1 WaitForAllBuffersAllocated FIDL")
        .expect("collection_1 WaitForAllBuffersAllocated domain");

    let allocate_result_3 = collection_3
        .wait_for_all_buffers_allocated(INF)
        .expect("collection_3 WaitForAllBuffersAllocated FIDL")
        .expect("collection_3 WaitForAllBuffersAllocated domain");

    let allocate_result_4 = collection_4
        .wait_for_all_buffers_allocated(INF)
        .expect("collection_4 WaitForAllBuffersAllocated FIDL")
        .expect("collection_4 WaitForAllBuffersAllocated domain");

    // Check rights
    let vmo_3 = allocate_result_3
        .buffer_collection_info
        .as_ref()
        .expect("info 3")
        .buffers
        .as_ref()
        .expect("buffers 3")[0]
        .vmo
        .as_ref()
        .expect("vmo 3");
    let info_3 = vmo_3.basic_info().expect("vmo_3 basic_info");
    assert!(info_3.rights.contains(zx::Rights::WRITE));

    let vmo_4 = allocate_result_4
        .buffer_collection_info
        .as_ref()
        .expect("info 4")
        .buffers
        .as_ref()
        .expect("buffers 4")[0]
        .vmo
        .as_ref()
        .expect("vmo 4");
    let info_4 = vmo_4.basic_info().expect("vmo_4 basic_info");
    assert!(!info_4.rights.contains(zx::Rights::WRITE));
}

#[cfg_attr(test, test)]
pub(crate) fn close_with_outstanding_wait_v2() {
    let _serial = serial_test_lock();
    let allocator_1 = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token_1 = TokenV2::new(token_client_1.into_channel());

    allocator_1
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server_1),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    token_1
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(token_server_2),
            ..Default::default()
        })
        .expect("token_1 Duplicate");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_1 = CollectionV2::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator_1
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(ClientEnd::new(token_1.into_channel())),
            buffer_collection_request: Some(collection_server_1),
            ..Default::default()
        })
        .expect("BindSharedCollection 1");

    let constraints_1 = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
            color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    collection_1
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_1),
            ..Default::default()
        })
        .expect("collection_1 SetConstraints");

    std::thread::scope(|s| {
        let collection_1_ref = &collection_1;
        let wait_thread = s.spawn(move || {
            let allocate_result_1 = collection_1_ref.wait_for_all_buffers_allocated(INF);
            assert!(
                matches!(
                    allocate_result_1,
                    Err(fidl::Error::ClientChannelClosed { epitaph, .. })
                        if epitaph.is_peer_closed()
                ),
                "expected PEER_CLOSED from WaitForAllBuffersAllocated, got: {allocate_result_1:?}"
            );
        });

        // Try to wait until the wait has been processed by the server.
        nanosleep_duration(zx::MonotonicDuration::from_seconds(5));

        let (collection_client_2, collection_server_2) =
            create_endpoints::<fsysmem2::BufferCollectionMarker>();
        let collection_2 = CollectionV2::new(collection_client_2.into_channel());

        collection_1.sync(INF).expect("collection_1 Sync");

        assert!(!token_client_2.channel().is_invalid());
        allocator_1
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(token_client_2),
                buffer_collection_request: Some(collection_server_2),
                ..Default::default()
            })
            .expect("BindSharedCollection 2");

        drop(collection_2);

        wait_thread.join().expect("wait_thread panicked");
    });

    verify_connectivity_v2(&allocator_1).expect("verify_connectivity_v2");
}

#[cfg_attr(test, test)]
pub(crate) fn constraints_retained_beyond_release_v2() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token_1 = TokenV2::new(token_client_1.into_channel());

    // Client 1 creates a token and new LogicalBufferCollection using
    // AllocateSharedCollection().
    allocator
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server_1),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();

    // Client 1 duplicates its token and gives the duplicate to client 2 (this
    // test is single proc, so both clients are coming from this client
    // process - normally the two clients would be in separate processes with
    // token_client_2 transferred to another participant).
    token_1
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(token_server_2),
            ..Default::default()
        })
        .expect("token_1 Duplicate");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_1 = CollectionV2::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(ClientEnd::new(token_1.into_channel())),
            buffer_collection_request: Some(collection_server_1),
            ..Default::default()
        })
        .expect("BindSharedCollection 1");

    set_default_collection_name_v2(&collection_1, "");

    let constraints_1 = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(2),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(64 * 1024),
            max_size_bytes: Some(64 * 1024),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    debug_assert!(
        constraints_1.buffer_memory_constraints.as_ref().unwrap().permitted_heaps.is_none()
    );

    // constraints_2 is just a copy of constraints_1 - since both participants
    // specify min_buffer_count_for_camping 2, the total number of allocated
    // buffers will be 4.
    let constraints_2 = constraints_1.clone();
    assert_eq!(constraints_2.min_buffer_count_for_camping, Some(2));

    collection_1
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_1),
            ..Default::default()
        })
        .expect("collection_1 SetConstraints");

    // Client 2 connects to sysmem separately.
    let allocator_2 = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2 2");

    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_2 = CollectionV2::new(collection_client_2.into_channel());

    // Just because we can, perform this sync as late as possible, just before
    // the BindSharedCollection() via allocator_2. Without this Sync(),
    // the BindSharedCollection() might arrive at the server before the
    // Duplicate() that delivered the server end of token_client_2 to sysmem,
    // which would cause sysmem to not recognize the token.
    collection_1.sync(INF).expect("collection_1 Sync");

    // client 1 will now do a Release(), but client 1's constraints will be
    // retained by the LogicalBufferCollection.
    collection_1.release().expect("collection_1 Release");
    // close client 1's channel.
    drop(collection_1);

    // Wait briefly so that LogicalBufferCollection will have seen the channel
    // closure of client 1 before client 2 sets constraints. If we wanted to
    // eliminate this sleep we could add a call to query how many
    // BufferCollection views still exist per LogicalBufferCollection, but that
    // call wouldn't be meant to be used by normal clients, so it seems best to
    // avoid adding such a call.
    nanosleep_duration(zx::MonotonicDuration::from_millis(250));

    assert!(!token_client_2.channel().is_invalid());
    allocator_2
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(token_client_2),
            buffer_collection_request: Some(collection_server_2),
            ..Default::default()
        })
        .expect("BindSharedCollection 2");

    set_default_collection_name_v2(&collection_2, "");

    // Not all constraints have been input (client 2 hasn't SetConstraints()
    // yet), so the buffers haven't been allocated yet.
    let check_result_2 =
        collection_2.check_all_buffers_allocated(INF).expect("collection_2 Check FIDL");
    assert_eq!(check_result_2, Err(fsysmem2::Error::Pending));

    collection_2
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_2),
            ..Default::default()
        })
        .expect("collection_2 SetConstraints");

    // Now that client 2 has SetConstraints(), the allocation will proceed, with
    // client 1's constraints included despite client 1 having done a Release().
    let allocate_result_2 = collection_2
        .wait_for_all_buffers_allocated(INF)
        .expect("collection_2 WaitForAllBuffersAllocated FIDL")
        .expect("collection_2 WaitForAllBuffersAllocated domain");

    // The fact that this is 4 instead of 2 proves that client 1's constraints
    // were taken into account.
    assert_eq!(
        allocate_result_2
            .buffer_collection_info
            .as_ref()
            .expect("buffer_collection_info")
            .buffers
            .as_ref()
            .expect("buffers")
            .len(),
        4
    );
}

#[cfg_attr(test, test)]
pub(crate) fn heap_constraints_v2() {
    let _serial = serial_test_lock();
    for is_id_unset in [false, true] {
        let collection =
            make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

        let mut heap = sysmem_version::make_heap(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0);
        if is_id_unset {
            // make sure not setting id field still works (defaults to 0 server-side) - this is also
            // covered in a couple other tests wrt amlogic-specific heaps
            heap.id = None;
        }
        let constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_TRANSFER_DST),
                ..Default::default()
            }),
            min_buffer_count_for_camping: Some(1),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(4 * 1024),
                max_size_bytes: Some(4 * 1024),
                physically_contiguous_required: Some(true),
                secure_required: Some(false),
                ram_domain_supported: Some(false),
                cpu_domain_supported: Some(false),
                inaccessible_domain_supported: Some(true),
                permitted_heaps: Some(vec![heap]),
                ..Default::default()
            }),
            ..Default::default()
        };

        collection
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            })
            .expect("SetConstraints");

        // This is the first round-trip to/from sysmem. A failure here can be due
        // to any step above failing async.
        let allocate_result = collection
            .wait_for_all_buffers_allocated(INF)
            .expect("WaitForAllBuffersAllocated FIDL")
            .expect("WaitForAllBuffersAllocated domain");
        let info = allocate_result.buffer_collection_info.as_ref().expect("buffer_collection_info");
        assert_eq!(info.buffers.as_ref().expect("buffers").len(), 1);
        let buffer_settings = info
            .settings
            .as_ref()
            .expect("settings")
            .buffer_settings
            .as_ref()
            .expect("buffer_settings");
        assert_eq!(buffer_settings.coherency_domain, Some(fsysmem2::CoherencyDomain::Inaccessible));
        let chosen_heap = buffer_settings.heap.as_ref().expect("heap");
        assert_eq!(chosen_heap.heap_type.as_deref(), Some(sysmem_heap::HEAP_TYPE_SYSTEM_RAM));
        assert_eq!(chosen_heap.id, Some(0));
        assert_eq!(buffer_settings.is_physically_contiguous, Some(true));
    }
}

#[cfg_attr(test, test)]
pub(crate) fn cpu_usage_and_inaccessible_domain_fails_v2() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(4 * 1024),
            max_size_bytes: Some(4 * 1024),
            physically_contiguous_required: Some(true),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(false),
            inaccessible_domain_supported: Some(true),
            permitted_heaps: Some(vec![sysmem_version::make_heap(
                sysmem_heap::HEAP_TYPE_SYSTEM_RAM,
                0,
            )]),
            ..Default::default()
        }),
        ..Default::default()
    };

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    let allocate_result = collection.wait_for_all_buffers_allocated(INF);
    // usage.cpu != 0 && inaccessible_domain_supported is expected to result in failure to
    // allocate.
    assert!(!matches!(allocate_result, Ok(Ok(_))));
}

#[cfg_attr(test, test)]
pub(crate) fn system_ram_heap_supports_all_domains_v2() {
    let _serial = serial_test_lock();
    let domains = [
        fsysmem2::CoherencyDomain::Cpu,
        fsysmem2::CoherencyDomain::Ram,
        fsysmem2::CoherencyDomain::Inaccessible,
    ];

    for domain in domains {
        let collection =
            make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

        let constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_TRANSFER_DST),
                ..Default::default()
            }),
            min_buffer_count_for_camping: Some(1),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(4 * 1024),
                max_size_bytes: Some(4 * 1024),
                physically_contiguous_required: Some(true),
                secure_required: Some(false),
                ram_domain_supported: Some(domain == fsysmem2::CoherencyDomain::Ram),
                cpu_domain_supported: Some(domain == fsysmem2::CoherencyDomain::Cpu),
                inaccessible_domain_supported: Some(
                    domain == fsysmem2::CoherencyDomain::Inaccessible,
                ),
                permitted_heaps: Some(vec![sysmem_version::make_heap(
                    sysmem_heap::HEAP_TYPE_SYSTEM_RAM,
                    0,
                )]),
                ..Default::default()
            }),
            ..Default::default()
        };

        collection
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            })
            .expect("SetConstraints");

        let allocate_result = collection
            .wait_for_all_buffers_allocated(INF)
            .unwrap_or_else(|e| {
                panic!("Failed Allocate(): domain supported = {}: {e:?}", domain.into_primitive())
            })
            .unwrap_or_else(|e| {
                panic!("Failed Allocate(): domain supported = {}: {e:?}", domain.into_primitive())
            });

        assert_eq!(
            allocate_result
                .buffer_collection_info
                .as_ref()
                .expect("buffer_collection_info")
                .settings
                .as_ref()
                .expect("settings")
                .buffer_settings
                .as_ref()
                .expect("buffer_settings")
                .coherency_domain,
            Some(domain),
            "Coherency domain doesn't match constraints"
        );
    }
}

#[cfg_attr(test, test)]
pub(crate) fn required_size_v2_deprecated() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::Nv12),
            color_spaces: Some(vec![fimages2::ColorSpace::Rec709]),
            min_size: Some(fmath::SizeU { width: 256, height: 256 }),
            max_size: Some(fmath::SizeU { width: u32::MAX, height: u32::MAX }),
            min_bytes_per_row: Some(256),
            max_bytes_per_row: Some(u32::MAX),
            max_width_times_height: Some(u32::MAX as u64),
            size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            bytes_per_row_divisor: Some(1),
            start_offset_divisor: Some(1),
            display_rect_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            required_max_size: Some(fmath::SizeU { width: 512, height: 1024 }),
            ..Default::default()
        }]),
        ..Default::default()
    };
    debug_assert!(constraints.buffer_memory_constraints.is_none());

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    let allocate_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");

    let info = allocate_result.buffer_collection_info.as_ref().expect("buffer_collection_info");
    let vmo_size = info.buffers.as_ref().expect("buffers")[0]
        .vmo
        .as_ref()
        .expect("vmo")
        .get_size()
        .expect("get_size");

    // The aggregated required_max_size gets added as an entry to required_max_size_list in the
    // response.
    let settings = info.settings.as_ref().expect("settings");
    let required_max_size_list = settings
        .image_format_constraints
        .as_ref()
        .expect("image_format_constraints")
        .required_max_size_list
        .as_ref()
        .expect("required_max_size_list");
    assert_eq!(required_max_size_list[0].width, 512);
    assert_eq!(required_max_size_list[0].height, 1024);

    // The buffer must be able to hold an image that's at least 512x1024 NV12, due to the required
    // max sizes above.
    let size_bytes =
        settings.buffer_settings.as_ref().expect("buffer_settings").size_bytes.expect("size_bytes");
    assert!(1024 * 512 * 3 / 2 <= size_bytes);
    assert!(1024 * 512 * 3 / 2 <= vmo_size);
}

#[cfg_attr(test, test)]
pub(crate) fn required_size_v2() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    const REQUIRED_SIZE: fmath::SizeU = fmath::SizeU { width: 512, height: 1024 };
    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::Nv12),
            color_spaces: Some(vec![fimages2::ColorSpace::Rec709]),
            min_size: Some(fmath::SizeU { width: 256, height: 256 }),
            max_size: Some(fmath::SizeU { width: u32::MAX, height: u32::MAX }),
            min_bytes_per_row: Some(256),
            max_bytes_per_row: Some(u32::MAX),
            max_width_times_height: Some(u32::MAX as u64),
            size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            bytes_per_row_divisor: Some(1),
            start_offset_divisor: Some(1),
            display_rect_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            required_max_size_list: Some(vec![REQUIRED_SIZE]),
            ..Default::default()
        }]),
        ..Default::default()
    };
    debug_assert!(constraints.buffer_memory_constraints.is_none());

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    let allocate_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");

    let info = allocate_result.buffer_collection_info.as_ref().expect("buffer_collection_info");
    let vmo_size = info.buffers.as_ref().expect("buffers")[0]
        .vmo
        .as_ref()
        .expect("vmo")
        .get_size()
        .expect("get_size");

    let settings = info.settings.as_ref().expect("settings");
    let ifc = settings.image_format_constraints.as_ref().expect("image_format_constraints");

    let mut entry_found = false;
    let mut extra_entries = 0u32;
    for entry in ifc.required_max_size_list.as_ref().expect("required_max_size_list") {
        if entry.width == REQUIRED_SIZE.width && entry.height == REQUIRED_SIZE.height {
            entry_found = true;
        } else {
            extra_entries += 1;
        }
    }
    assert!(entry_found);
    assert_eq!(extra_entries, 0);

    // Entries in required_max_size_list don't get propagated to deprecated required_max_size.
    let required_max_size = ifc.required_max_size.expect("required_max_size");
    assert_eq!(required_max_size.width, 0);
    assert_eq!(required_max_size.height, 0);

    // The buffer must be able to hold an image that's at least 512x1024 NV12, due to the required
    // max sizes above.
    let size_bytes =
        settings.buffer_settings.as_ref().expect("buffer_settings").size_bytes.expect("size_bytes");
    assert!(1024 * 512 * 3 / 2 <= size_bytes);
    assert!(1024 * 512 * 3 / 2 <= vmo_size);
}

#[cfg_attr(test, test)]
pub(crate) fn required_size_multiple_entries_v2() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    // portrait and landscape must each fit in the buffer, but this doesn't mean the buffer will be
    // large enough to store 1024x1024
    //
    // The bytes_per_row will round up to 512 given other constraints.
    const REQUIRED_SIZE_PORTRAIT: fmath::SizeU = fmath::SizeU { width: 500, height: 1000 };
    // The bytes_per_row will round up to 1024 given other constraints.
    const REQUIRED_SIZE_LANDSCAPE: fmath::SizeU = fmath::SizeU { width: 1000, height: 500 };

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::Nv12),
            color_spaces: Some(vec![fimages2::ColorSpace::Rec709]),
            min_size: Some(fmath::SizeU { width: 256, height: 256 }),
            max_size: Some(fmath::SizeU { width: u32::MAX, height: u32::MAX }),
            min_bytes_per_row: Some(256),
            max_bytes_per_row: Some(u32::MAX),
            max_width_times_height: Some(u32::MAX as u64),
            size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            // force the portrait and landscape cases below to have different image sizes
            bytes_per_row_divisor: Some(512),
            start_offset_divisor: Some(1),
            display_rect_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            required_max_size_list: Some(vec![REQUIRED_SIZE_PORTRAIT, REQUIRED_SIZE_LANDSCAPE]),
            ..Default::default()
        }]),
        ..Default::default()
    };
    debug_assert!(constraints.buffer_memory_constraints.is_none());

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    let allocate_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");

    let info = allocate_result.buffer_collection_info.as_ref().expect("buffer_collection_info");
    let vmo_size = info.buffers.as_ref().expect("buffers")[0]
        .vmo
        .as_ref()
        .expect("vmo")
        .get_size()
        .expect("get_size");

    let settings = info.settings.as_ref().expect("settings");
    let ifc = settings.image_format_constraints.as_ref().expect("image_format_constraints");

    // Entries in required_max_size_list don't get propagated to deprecated required_max_size.
    let required_max_size = ifc.required_max_size.expect("required_max_size");
    assert_eq!(required_max_size.width, 0);
    assert_eq!(required_max_size.height, 0);

    // these aren't redundant with each other (and no other entries) so they must both be found
    let mut portrait_entry_found = false;
    let mut landscape_entry_found = false;
    let mut extra_entries = 0u32;
    for entry in ifc.required_max_size_list.as_ref().expect("required_max_size_list") {
        if entry.width == REQUIRED_SIZE_PORTRAIT.width
            && entry.height == REQUIRED_SIZE_PORTRAIT.height
        {
            portrait_entry_found = true;
        } else if entry.width == REQUIRED_SIZE_LANDSCAPE.width
            && entry.height == REQUIRED_SIZE_LANDSCAPE.height
        {
            landscape_entry_found = true;
        } else {
            extra_entries += 1;
        }
    }
    assert!(portrait_entry_found);
    assert!(landscape_entry_found);
    assert_eq!(extra_entries, 0);

    let size_bytes =
        settings.buffer_settings.as_ref().expect("buffer_settings").size_bytes.expect("size_bytes");
    // In these checks, the first number is the bytes_per_row not width.
    //
    // Buffer must be able to hold 512x1000 NV12, due to an entry in required_max_size_list above.
    assert!(512 * 1000 * 3 / 2 <= size_bytes);
    assert!(512 * 1000 * 3 / 2 <= vmo_size);
    // Buffer must be able to hold 1024x500 NV12, due to an entry in required_max_size_list above.
    assert!(1024 * 500 * 3 / 2 <= size_bytes);
    assert!(1024 * 500 * 3 / 2 <= vmo_size);
    // However, the buffer won't be large enough to store 1000x1000 (or 1024x1000) because the entries
    // apply separately, and are not aggregated like multiple clients' required_max_size, which is
    // deprecated because of that aggregation behavior not being memory-efficient (or convenient) for
    // portrait and landscape cases.
    assert!(1000 * 1000 * 3 / 2 > size_bytes);
    // vmo_size having rounded up to a page boundary isn't enough to break this check
    assert!(1000 * 1000 * 3 / 2 > vmo_size);
}

#[cfg_attr(test, test)]
pub(crate) fn required_size_multiple_entries_two_clients_redundant_entries_v2() {
    let _serial = serial_test_lock();
    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);
    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    // parent constraints first; we'll copy these for parent, then override fields for child

    // portrait and landscape must each fit in the buffer, but this doesn't mean the buffer will be
    // large enough to store 1024x1024
    //
    // The bytes_per_row will round up to 512 given other constraints.
    const REQUIRED_SIZE_PORTRAIT: fmath::SizeU = fmath::SizeU { width: 500, height: 1000 };
    // The bytes_per_row will round up to 1024 given other constraints.
    const REQUIRED_SIZE_LANDSCAPE: fmath::SizeU = fmath::SizeU { width: 1000, height: 500 };

    let mut constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::Nv12),
            color_spaces: Some(vec![fimages2::ColorSpace::Rec709]),
            min_size: Some(fmath::SizeU { width: 256, height: 256 }),
            max_size: Some(fmath::SizeU { width: u32::MAX, height: u32::MAX }),
            min_bytes_per_row: Some(256),
            max_bytes_per_row: Some(u32::MAX),
            max_width_times_height: Some(u32::MAX as u64),
            size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            bytes_per_row_divisor: Some(1),
            start_offset_divisor: Some(1),
            display_rect_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            required_max_size_list: Some(vec![REQUIRED_SIZE_PORTRAIT, REQUIRED_SIZE_LANDSCAPE]),
            ..Default::default()
        }]),
        ..Default::default()
    };
    debug_assert!(constraints.buffer_memory_constraints.is_none());

    // intentional copy/clone
    parent_collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints.clone()),
            ..Default::default()
        })
        .expect("parent SetConstraints");

    // child constraints fixup
    const REQUIRED_SIZE_PORTRAIT_LARGER: fmath::SizeU = fmath::SizeU { width: 502, height: 1002 };
    const REQUIRED_SIZE_LANDSCAPE_LARGER: fmath::SizeU = fmath::SizeU { width: 1002, height: 502 };
    constraints.image_format_constraints.as_mut().unwrap()[0].required_max_size_list =
        Some(vec![REQUIRED_SIZE_PORTRAIT_LARGER, REQUIRED_SIZE_LANDSCAPE_LARGER]);
    child_collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("child SetConstraints");

    let parent_allocate_result = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated domain");

    let child_allocate_result = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated domain");

    let both_results = [&parent_allocate_result, &child_allocate_result];

    let mut vmo_size = 0u64;
    for result in both_results {
        let local_vmo_size = result
            .buffer_collection_info
            .as_ref()
            .expect("buffer_collection_info")
            .buffers
            .as_ref()
            .expect("buffers")[0]
            .vmo
            .as_ref()
            .expect("vmo")
            .get_size()
            .expect("get_size");
        if vmo_size != 0 {
            assert_eq!(local_vmo_size, vmo_size);
        }
        vmo_size = local_vmo_size;
    }
    assert_ne!(vmo_size, 0);

    // Entries in required_max_size_list don't get propagated to deprecated required_max_size.
    for result in both_results {
        let required_max_size = result
            .buffer_collection_info
            .as_ref()
            .expect("buffer_collection_info")
            .settings
            .as_ref()
            .expect("settings")
            .image_format_constraints
            .as_ref()
            .expect("image_format_constraints")
            .required_max_size
            .expect("required_max_size");
        assert_eq!(required_max_size.width, 0);
        assert_eq!(required_max_size.height, 0);
    }

    for result in both_results {
        // these aren't redundant with each other (and no other entries) so they must both be found
        let mut portrait_entry_found = false;
        let mut landscape_entry_found = false;
        let mut extra_entries = 0u32;
        // the "*Larger" entries are the only ones that remain after redundant entries are removed
        // by the server
        let list = result
            .buffer_collection_info
            .as_ref()
            .expect("buffer_collection_info")
            .settings
            .as_ref()
            .expect("settings")
            .image_format_constraints
            .as_ref()
            .expect("image_format_constraints")
            .required_max_size_list
            .as_ref()
            .expect("required_max_size_list");
        for entry in list {
            if entry.width == REQUIRED_SIZE_PORTRAIT_LARGER.width
                && entry.height == REQUIRED_SIZE_PORTRAIT_LARGER.height
            {
                portrait_entry_found = true;
            } else if entry.width == REQUIRED_SIZE_LANDSCAPE_LARGER.width
                && entry.height == REQUIRED_SIZE_LANDSCAPE_LARGER.height
            {
                landscape_entry_found = true;
            } else {
                extra_entries += 1;
            }
        }
        assert!(portrait_entry_found);
        assert!(landscape_entry_found);
        assert_eq!(extra_entries, 0);
    }

    for result in both_results {
        let size_bytes = result
            .buffer_collection_info
            .as_ref()
            .expect("buffer_collection_info")
            .settings
            .as_ref()
            .expect("settings")
            .buffer_settings
            .as_ref()
            .expect("buffer_settings")
            .size_bytes
            .expect("size_bytes");
        // In these checks, the first number is the bytes_per_row not width.
        //
        // Buffer must be able to hold 502x1002 NV12, due to an entry in required_max_size_list
        // above.
        let larger_portrait_image_size = u64::from(REQUIRED_SIZE_PORTRAIT_LARGER.width)
            * u64::from(REQUIRED_SIZE_PORTRAIT_LARGER.height)
            * 3
            / 2;
        assert!(larger_portrait_image_size <= size_bytes);
        assert!(larger_portrait_image_size <= vmo_size);
        // Buffer must be able to hold 1002x502 NV12, due to an entry in required_max_size_list
        // above.
        let larger_landscape_image_size = u64::from(REQUIRED_SIZE_LANDSCAPE_LARGER.width)
            * u64::from(REQUIRED_SIZE_LANDSCAPE_LARGER.height)
            * 3
            / 2;
        assert!(larger_landscape_image_size <= size_bytes);
        assert!(larger_landscape_image_size <= vmo_size);
        // However, the buffer won't be large enough to store 1002x1002 because the entries apply
        // separately, and are not aggregated like multiple clients' required_max_size, which is
        // deprecated because of that aggregation behavior not being memory-efficient (or
        // convenient) for portrait and landscape cases.
        let too_large_image_size = u64::from(REQUIRED_SIZE_LANDSCAPE_LARGER.width)
            * u64::from(REQUIRED_SIZE_PORTRAIT_LARGER.height)
            * 3
            / 2;
        assert!(too_large_image_size > size_bytes);
        // vmo_size having rounded up to a page boundary isn't enough to break this check
        assert!(too_large_image_size > vmo_size);
    }
}

// min_bytes_per_row should account for the bytes_per_row_divisor.
#[cfg_attr(test, test)]
pub(crate) fn bytes_per_row_min_row_v2() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    const BYTES_PER_ROW_DIVISOR: u32 = 64;
    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
            min_size: Some(fmath::SizeU { width: 254, height: 256 }),
            max_size: Some(fmath::SizeU { width: u32::MAX, height: u32::MAX }),
            min_bytes_per_row: Some(256),
            max_bytes_per_row: Some(u32::MAX),
            max_width_times_height: Some(u32::MAX as u64),
            size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            bytes_per_row_divisor: Some(BYTES_PER_ROW_DIVISOR),
            start_offset_divisor: Some(1),
            display_rect_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            ..Default::default()
        }]),
        ..Default::default()
    };
    debug_assert!(constraints.buffer_memory_constraints.is_none());

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    let allocate_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");

    let out_constraints = allocate_result
        .buffer_collection_info
        .as_ref()
        .expect("buffer_collection_info")
        .settings
        .as_ref()
        .expect("settings")
        .image_format_constraints
        .as_ref()
        .expect("image_format_constraints");
    let min_bpr = out_constraints.min_bytes_per_row.expect("min_bytes_per_row");
    assert_eq!(min_bpr % BYTES_PER_ROW_DIVISOR, 0, "min_bytes_per_row={min_bpr}");
}

#[cfg_attr(test, test)]
pub(crate) fn cpu_usage_and_no_buffer_memory_constraints_v2() {
    let _serial = serial_test_lock();
    let allocator_1 = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token_1 = TokenV2::new(token_client_1.into_channel());

    allocator_1
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server_1),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    token_1
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(token_server_2),
            ..Default::default()
        })
        .expect("token_1 Duplicate");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_1 = CollectionV2::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator_1
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(ClientEnd::new(token_1.into_channel())),
            buffer_collection_request: Some(collection_server_1),
            ..Default::default()
        })
        .expect("BindSharedCollection 1");

    set_default_collection_name_v2(&collection_1, "");

    // First client has CPU usage constraints but no buffer memory constraints.
    let constraints_1 = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        ..Default::default()
    };
    debug_assert!(constraints_1.buffer_memory_constraints.is_none());

    let constraints_2 = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            // must be at least 1 else no participant has specified min size
            min_size_bytes: Some(1),
            max_size_bytes: Some(0xffff_ffff),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(true),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    debug_assert!(
        constraints_2.buffer_memory_constraints.as_ref().unwrap().permitted_heaps.is_none()
    );

    collection_1
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_1),
            ..Default::default()
        })
        .expect("collection_1 SetConstraints");

    let allocator_2 = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2 2");

    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_2 = CollectionV2::new(collection_client_2.into_channel());

    collection_1.sync(INF).expect("collection_1 Sync");

    assert!(!token_client_2.channel().is_invalid());
    allocator_2
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(token_client_2),
            buffer_collection_request: Some(collection_server_2),
            ..Default::default()
        })
        .expect("BindSharedCollection 2");

    collection_2
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_2),
            ..Default::default()
        })
        .expect("collection_2 SetConstraints");

    let allocate_result_1 = collection_1
        .wait_for_all_buffers_allocated(INF)
        .expect("collection_1 WaitForAllBuffersAllocated FIDL")
        .expect("collection_1 WaitForAllBuffersAllocated domain");
    assert_eq!(
        allocate_result_1
            .buffer_collection_info
            .as_ref()
            .expect("buffer_collection_info")
            .settings
            .as_ref()
            .expect("settings")
            .buffer_settings
            .as_ref()
            .expect("buffer_settings")
            .coherency_domain,
        Some(fsysmem2::CoherencyDomain::Cpu)
    );
}

#[cfg_attr(test, test)]
pub(crate) fn contiguous_system_ram_is_cached_v2() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_TRANSFER_DST),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(4 * 1024),
            max_size_bytes: Some(4 * 1024),
            physically_contiguous_required: Some(true),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            // Constraining this to SYSTEM_RAM is redundant for now.
            permitted_heaps: Some(vec![sysmem_version::make_heap(
                sysmem_heap::HEAP_TYPE_SYSTEM_RAM,
                0,
            )]),
            ..Default::default()
        }),
        ..Default::default()
    };

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let allocate_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");
    let info = allocate_result.buffer_collection_info.as_ref().expect("buffer_collection_info");
    let buffers = info.buffers.as_ref().expect("buffers");
    assert_eq!(buffers.len(), 1);
    let buffer_settings = info
        .settings
        .as_ref()
        .expect("settings")
        .buffer_settings
        .as_ref()
        .expect("buffer_settings");
    assert_eq!(buffer_settings.coherency_domain, Some(fsysmem2::CoherencyDomain::Cpu));
    let heap = buffer_settings.heap.as_ref().expect("heap");
    assert_eq!(heap.heap_type.as_deref(), Some(sysmem_heap::HEAP_TYPE_SYSTEM_RAM));
    assert_eq!(heap.id, Some(0));
    assert_eq!(buffer_settings.is_physically_contiguous, Some(true));

    // We could potentially map and try some non-aligned accesses, but on x64
    // that'd just work anyway IIRC, so just directly check if the cache policy
    // is cached so that non-aligned accesses will work on aarch64.
    //
    // We're intentionally only requiring this to be true in a test that
    // specifies CoherencyDomain::Cpu - intentionally don't care for
    // CoherencyDomain::Ram or CoherencyDomain::Inaccessible (when not protected).
    // CoherencyDomain::Inaccessible + protected has a separate test.
    let vmo_info = buffers[0].vmo.as_ref().expect("vmo").info().expect("vmo info");
    assert_eq!(vmo_info.cache_policy(), zx::CachePolicy::Cached);
}

#[cfg_attr(test, test)]
pub(crate) fn contiguous_system_ram_is_recycled_v2() {
    let _serial = serial_test_lock();
    // This needs to be larger than RAM, to know that this test is really checking if the
    // allocations are being recycled, regardless of what allocation strategy sysmem might be using.
    //
    // Unfortunately, at least under QEMU, allocating zx::system_get_physmem() * 2 takes longer than
    // the test watchdog, so instead of timing out, we early out with println and fake "success" if
    // that happens.
    //
    // This test currently relies on timeliness/ordering of the ZX_VMO_ZERO_CHILDREN signal and
    // notification to sysmem of that signal vs. allocation of more BufferCollection(s), which to
    // some extent could be viewed as an invalid thing to depend on, but on the other hand, if those
    // mechanisms _are_ delayed too much, in practice we might have problems, so ... for now the
    // test is not ashamed to be relying on that.
    let total_bytes_to_allocate = zx::system_get_physmem() * 2;
    let mut total_bytes_allocated = 0u64;
    const BYTES_TO_ALLOCATE_PER_PASS: u64 = 2 * 1024 * 1024;
    let deadline_time = zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(10));
    let mut iteration_count = 0i64;
    let start_time = zx::MonotonicInstant::get();
    while total_bytes_allocated < total_bytes_to_allocate {
        if zx::MonotonicInstant::get() > deadline_time {
            // Otherwise, we'd potentially trigger the test watchdog. So far we've only seen this
            // happen in QEMU environments.
            println!(
                "\ncontiguous_system_ram_is_recycled_v2() internal timeout - fake success - \
                 total_bytes_allocated so far: {total_bytes_allocated}"
            );
            break;
        }

        let collection =
            make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

        let constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_TRANSFER_DST),
                ..Default::default()
            }),
            min_buffer_count_for_camping: Some(1),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(BYTES_TO_ALLOCATE_PER_PASS),
                max_size_bytes: Some(BYTES_TO_ALLOCATE_PER_PASS),
                physically_contiguous_required: Some(true),
                secure_required: Some(false),
                ram_domain_supported: Some(false),
                cpu_domain_supported: Some(true),
                inaccessible_domain_supported: Some(false),
                // Constraining this to SYSTEM_RAM is redundant for now.
                permitted_heaps: Some(vec![sysmem_version::make_heap(
                    sysmem_heap::HEAP_TYPE_SYSTEM_RAM,
                    0,
                )]),
                ..Default::default()
            }),
            ..Default::default()
        };

        collection
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            })
            .expect("SetConstraints");

        // This is the first round-trip to/from sysmem. A failure here can be due
        // to any step above failing async.
        let allocate_result = collection
            .wait_for_all_buffers_allocated(INF)
            .expect("WaitForAllBuffersAllocated FIDL")
            .expect("WaitForAllBuffersAllocated domain");

        let info = allocate_result.buffer_collection_info.as_ref().expect("buffer_collection_info");
        assert_eq!(info.buffers.as_ref().expect("buffers").len(), 1);
        let buffer_settings = info
            .settings
            .as_ref()
            .expect("settings")
            .buffer_settings
            .as_ref()
            .expect("buffer_settings");
        assert_eq!(buffer_settings.coherency_domain, Some(fsysmem2::CoherencyDomain::Cpu));
        let heap = buffer_settings.heap.as_ref().expect("heap");
        assert_eq!(heap.heap_type.as_deref(), Some(sysmem_heap::HEAP_TYPE_SYSTEM_RAM));
        assert_eq!(heap.id, Some(0));
        assert_eq!(buffer_settings.is_physically_contiguous, Some(true));

        total_bytes_allocated += BYTES_TO_ALLOCATE_PER_PASS;
        iteration_count += 1;

        // Dropping `collection` and `allocate_result` should recycle the space used by the VMOs
        // for reuse so that more can be allocated.
    }
    let end_time = zx::MonotonicInstant::get();
    let duration_per_iteration = (end_time - start_time) / iteration_count.max(1);

    println!(
        "duration_per_iteration: {}us, or {}ms",
        duration_per_iteration.into_micros(),
        duration_per_iteration.into_millis()
    );

    if total_bytes_allocated >= total_bytes_to_allocate {
        println!("\ncontiguous_system_ram_is_recycled_v2() real success");
    }
}

#[cfg_attr(test, test)]
pub(crate) fn only_none_usage_fails_v2() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            none: Some(fsysmem2::NONE_USAGE),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(3),
        min_buffer_count: Some(5),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(64 * 1024),
            max_size_bytes: Some(128 * 1024),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    debug_assert!(
        constraints.buffer_memory_constraints.as_ref().unwrap().permitted_heaps.is_none()
    );
    debug_assert!(constraints.image_format_constraints.is_none());

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    let allocate_result = collection.wait_for_all_buffers_allocated(INF);
    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    //
    // If the aggregate usage only has "none" usage, allocation should fail.
    // Because we weren't waiting at the time that allocation failed, we don't
    // necessarily get a response from the wait.
    assert!(!matches!(allocate_result, Ok(Ok(_))));
}

#[cfg_attr(test, test)]
pub(crate) fn none_usage_and_other_usage_from_single_participant_fails_v2() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    collection
        .set_debug_client_info(&fsysmem2::NodeSetDebugClientInfoRequest {
            name: Some("TestClient".to_string()),
            id: Some(6),
            ..Default::default()
        })
        .expect("SetDebugClientInfo");

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            // Specify both "none" and "cpu" usage from a single participant, which will
            // cause allocation failure.
            none: Some(fsysmem2::NONE_USAGE),
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(3),
        min_buffer_count: Some(5),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(64 * 1024),
            max_size_bytes: Some(128 * 1024),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    debug_assert!(
        constraints.buffer_memory_constraints.as_ref().unwrap().permitted_heaps.is_none()
    );
    debug_assert!(constraints.image_format_constraints.is_none());

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    let allocate_result = collection.wait_for_all_buffers_allocated(INF);
    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    //
    // If the aggregate usage has both "none" usage and "cpu" usage from a
    // single participant, allocation should fail.
    assert!(!matches!(allocate_result, Ok(Ok(_))));
}

#[cfg_attr(test, test)]
pub(crate) fn none_usage_with_separate_other_usage_succeeds_v2() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token_1 = TokenV2::new(token_client_1.into_channel());

    // Client 1 creates a token and new LogicalBufferCollection using
    // AllocateSharedCollection().
    allocator
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server_1),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();

    // Client 1 duplicates its token and gives the duplicate to client 2 (this
    // test is single proc, so both clients are coming from this client
    // process - normally the two clients would be in separate processes with
    // token_client_2 transferred to another participant).
    token_1
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(token_server_2),
            ..Default::default()
        })
        .expect("token_1 Duplicate");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_1 = CollectionV2::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(ClientEnd::new(token_1.into_channel())),
            buffer_collection_request: Some(collection_server_1),
            ..Default::default()
        })
        .expect("BindSharedCollection 1");

    set_default_collection_name_v2(&collection_1, "");

    let constraints_1 = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            none: Some(fsysmem2::NONE_USAGE),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(3),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(64 * 1024),
            max_size_bytes: Some((512 * 512) * 3 / 2),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    debug_assert!(
        constraints_1.buffer_memory_constraints.as_ref().unwrap().permitted_heaps.is_none()
    );

    // Start with constraints_2 a copy of constraints_1.
    let mut constraints_2 = constraints_1.clone();
    // Modify constraints_2 to set non-"none" usage.
    let usage_2 = constraints_2.usage.as_mut().unwrap();
    usage_2.none = None;
    usage_2.vulkan = Some(fsysmem2::VULKAN_IMAGE_USAGE_TRANSFER_DST);

    collection_1
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_1),
            ..Default::default()
        })
        .expect("collection_1 SetConstraints");

    // Client 2 connects to sysmem separately.
    let allocator_2 = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2 2");

    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_2 = CollectionV2::new(collection_client_2.into_channel());

    // Just because we can, perform this sync as late as possible, just before
    // the BindSharedCollection() via allocator_2. Without this Sync(),
    // the BindSharedCollection() might arrive at the server before the
    // Duplicate() that delivered the server end of token_client_2 to sysmem,
    // which would cause sysmem to not recognize the token.
    collection_1.sync(INF).expect("collection_1 Sync");

    assert!(!token_client_2.channel().is_invalid());
    allocator_2
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(token_client_2),
            buffer_collection_request: Some(collection_server_2),
            ..Default::default()
        })
        .expect("BindSharedCollection 2");

    collection_2
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_2),
            ..Default::default()
        })
        .expect("collection_2 SetConstraints");

    // Only after both participants (both clients) have SetConstraints() will
    // the allocation be successful.
    //
    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    //
    // Success when at least one participant specifies "none" usage and at least
    // one participant specifies a usage other than "none".
    collection_1
        .wait_for_all_buffers_allocated(INF)
        .expect("collection_1 WaitForAllBuffersAllocated FIDL")
        .expect("collection_1 WaitForAllBuffersAllocated domain");
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_bgr24_v2() {
    let _serial = serial_test_lock();
    const WIDTH: u32 = 600;
    const HEIGHT: u32 = 1;
    const BYTES_PER_PIXEL_RGB_888: u32 = 3;
    const STRIDE: u32 = WIDTH * BYTES_PER_PIXEL_RGB_888;
    const DIVISOR: u32 = 32;
    const STRIDE_ALIGN: u32 = (STRIDE + DIVISOR - 1) & !(DIVISOR - 1);

    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(3),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(u64::from(STRIDE)),
            max_size_bytes: Some(u64::from(STRIDE_ALIGN)),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(true),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            permitted_heaps: Some(vec![sysmem_version::make_heap(
                sysmem_heap::HEAP_TYPE_SYSTEM_RAM,
                0,
            )]),
            ..Default::default()
        }),
        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::B8G8R8),
            color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
            // The min dimensions intentionally imply a min size that's larger than
            // buffer_memory_constraints.min_size_bytes.
            min_size: Some(fmath::SizeU { width: WIDTH, height: HEIGHT }),
            max_size: Some(fmath::SizeU { width: u32::MAX, height: u32::MAX }),
            min_bytes_per_row: Some(STRIDE),
            max_bytes_per_row: Some(u32::MAX),
            max_width_times_height: Some(u32::MAX as u64),
            size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            bytes_per_row_divisor: Some(DIVISOR),
            start_offset_divisor: Some(DIVISOR),
            display_rect_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
            ..Default::default()
        }]),
        ..Default::default()
    };

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let allocate_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");

    let buffer_collection_info =
        allocate_result.buffer_collection_info.expect("buffer_collection_info");
    let buffers = buffer_collection_info.buffers.as_ref().expect("buffers");
    assert_eq!(buffers.len(), 3);
    let settings = buffer_collection_info.settings.as_ref().expect("settings");
    let buffer_settings = settings.buffer_settings.as_ref().expect("buffer_settings");
    let settings_size_bytes = buffer_settings.size_bytes.expect("size_bytes");
    assert_eq!(settings_size_bytes, u64::from(STRIDE_ALIGN));
    assert_eq!(buffer_settings.is_physically_contiguous, Some(false));
    assert_eq!(buffer_settings.is_secure, Some(false));
    assert_eq!(buffer_settings.coherency_domain, Some(fsysmem2::CoherencyDomain::Cpu));
    // We specified image_format_constraints so the result must also have
    // image_format_constraints.
    let ifc = settings.image_format_constraints.as_ref().expect("image_format_constraints");
    assert_eq!(ifc.pixel_format, Some(fimages2::PixelFormat::B8G8R8));

    for buffer in buffers {
        let vmo = buffer.vmo.as_ref().expect("buffer vmo");
        assert!(!vmo.is_invalid());
        let size_bytes = vmo.get_size().expect("vmo get_size");
        // The portion of the VMO the client can use is large enough to hold the min image size,
        // despite the min buffer size being smaller.
        assert!(settings_size_bytes >= u64::from(STRIDE_ALIGN));
        // The vmo has room for the nominal size of the portion of the VMO the client can use.
        assert!(
            buffer.vmo_usable_start.expect("vmo_usable_start") + settings_size_bytes <= size_bytes
        );
    }
}

// Test that closing a token handle that's had Release() called on it doesn't crash sysmem.
#[cfg_attr(test, test)]
pub(crate) fn release_token_v2() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token_1 = TokenV2::new(token_client_1.into_channel());

    allocator
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server_1),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let token_2 = TokenV2::new(token_client_2.into_channel());

    token_1
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(token_server_2),
            ..Default::default()
        })
        .expect("token_1 Duplicate");

    token_1.sync(INF).expect("token_1 Sync");
    token_1.release().expect("token_1 Release");
    drop(token_1);

    // Try to ensure sysmem processes the token closure before the sync.
    nanosleep_duration(zx::MonotonicDuration::from_millis(5));

    token_2.sync(INF).expect("token_2 Sync");
}

#[cfg(not(test))]
pub(crate) const BOOTFS_TESTS: &[sysmem_test_common::BootfsTest] = sysmem_test_common::bootfs_tests![
    service_connection_v2,
    verify_buffer_collection_token_v2,
    token_one_participant_no_image_constraints_v2,
    token_one_participant_colorspace_ranking_v2,
    attach_lifetime_tracking_v2,
    token_one_participant_with_image_constraints_v2,
    min_buffer_count_v2,
    buffer_name_v2,
    no_token_v2,
    no_sync_v2,
    multiple_participants_v2,
    contiguous_and_non_contiguous_mix_v2,
    complicated_format_modifiers_v2,
    multiple_participants_colorspace_ranking_v2,
    multiple_participants_two_image_format_constraints_same_pixel_format_compatible_colorspaces_v2,
    duplicate_sync_v2,
    close_with_outstanding_wait_v2,
    constraints_retained_beyond_release_v2,
    heap_constraints_v2,
    cpu_usage_and_inaccessible_domain_fails_v2,
    system_ram_heap_supports_all_domains_v2,
    required_size_v2_deprecated,
    required_size_v2,
    required_size_multiple_entries_v2,
    required_size_multiple_entries_two_clients_redundant_entries_v2,
    bytes_per_row_min_row_v2,
    cpu_usage_and_no_buffer_memory_constraints_v2,
    contiguous_system_ram_is_cached_v2,
    contiguous_system_ram_is_recycled_v2,
    only_none_usage_fails_v2,
    none_usage_and_other_usage_from_single_participant_fails_v2,
    none_usage_with_separate_other_usage_succeeds_v2,
    pixel_format_bgr24_v2,
    release_token_v2,
];
