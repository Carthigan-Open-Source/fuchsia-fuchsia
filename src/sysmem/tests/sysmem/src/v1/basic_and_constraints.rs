// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::helpers::{
    CollectionV1, INF, SAME_RIGHTS_U32, TokenV1, connect_to_sysmem_service_v1, create_clients_v1,
    default_v1_buffer_memory_constraints, default_v1_constraints,
    make_single_participant_collection_v1, set_default_collection_name_v1, verify_connectivity_v1,
};
use fidl::endpoints::{ClientEnd, SynchronousProxy, create_endpoints};
use fidl_fuchsia_sysmem as fsysmem;
use rand::RngExt as _;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use sysmem_test_common::{get_related_koid, nanosleep_duration, serial_test_lock};

fn assert_peer_closed(err: fidl::Error) {
    assert!(
        matches!(err, fidl::Error::ClientChannelClosed { epitaph: fidl::Epitaph::PeerClosed, .. }),
        "expected PEER_CLOSED, got {err:?}"
    );
}

#[cfg_attr(test, test)]
pub(crate) fn service_connection_v1() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");
    verify_connectivity_v1(&allocator).expect("verify_connectivity_v1");
}

#[cfg_attr(test, test)]
pub(crate) fn verify_buffer_collection_token_v1() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");

    let (token_client, token_server) = create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let token = TokenV1::new(token_client.into_channel());

    allocator.allocate_shared_collection(token_server).expect("AllocateSharedCollection");

    let (token2_client, token2_server) = create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let token2 = TokenV1::new(token2_client.into_channel());

    token.duplicate(SAME_RIGHTS_U32, token2_server).expect("token Duplicate");

    let (not_token_client, _not_token_server) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();

    token.sync(INF).expect("token Sync");
    token2.sync(INF).expect("token2 Sync");

    let is_known_1 = allocator
        .validate_buffer_collection_token(
            get_related_koid(token.as_channel().as_handle_ref()).raw_koid(),
            INF,
        )
        .expect("ValidateBufferCollectionToken 1");
    assert!(is_known_1);

    let is_known_2 = allocator
        .validate_buffer_collection_token(
            get_related_koid(token2.as_channel().as_handle_ref()).raw_koid(),
            INF,
        )
        .expect("ValidateBufferCollectionToken 2");
    assert!(is_known_2);

    let is_known_not_known = allocator
        .validate_buffer_collection_token(
            get_related_koid(not_token_client.channel().as_handle_ref()).raw_koid(),
            INF,
        )
        .expect("ValidateBufferCollectionToken not_known");
    assert!(!is_known_not_known);
}

#[cfg_attr(test, test)]
pub(crate) fn token_one_participant_no_image_constraints_v1() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints.min_buffer_count_for_camping = 3;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 64 * 1024,
        max_size_bytes: 128 * 1024,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };
    debug_assert_eq!(constraints.image_format_constraints_count, 0);
    collection.set_constraints(true, &constraints).expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let (status, buffer_collection_info) =
        collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
    zx::Status::ok(status).expect("WaitForBuffersAllocated status");

    assert_eq!(buffer_collection_info.buffer_count, 3);
    assert_eq!(buffer_collection_info.settings.buffer_settings.size_bytes, 64 * 1024);
    assert!(!buffer_collection_info.settings.buffer_settings.is_physically_contiguous);
    assert!(!buffer_collection_info.settings.buffer_settings.is_secure);
    assert_eq!(
        buffer_collection_info.settings.buffer_settings.coherency_domain,
        fsysmem::CoherencyDomain::Cpu
    );
    assert!(!buffer_collection_info.settings.has_image_format_constraints);

    for (i, buffer) in buffer_collection_info.buffers.iter().enumerate() {
        if i < 3 {
            let vmo = buffer.vmo.as_ref().expect("expected valid VMO");
            let size_bytes = vmo.get_size().expect("vmo get_size");
            assert_eq!(size_bytes, 64 * 1024);
        } else {
            assert!(buffer.vmo.is_none());
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn token_one_participant_colorspace_ranking_v1() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints.min_buffer_count_for_camping = 1;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 64 * 1024,
        max_size_bytes: 128 * 1024,
        cpu_domain_supported: true,
        ..default_v1_buffer_memory_constraints()
    };
    constraints.image_format_constraints_count = 1;
    let image_constraints = &mut constraints.image_format_constraints[0];
    image_constraints.pixel_format.type_ = fsysmem::PixelFormatType::Nv12;
    image_constraints.color_spaces_count = 3;
    image_constraints.color_space[0] =
        fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec601Pal };
    image_constraints.color_space[1] =
        fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec601PalFullRange };
    image_constraints.color_space[2] =
        fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec709 };

    collection.set_constraints(true, &constraints).expect("SetConstraints");

    let (status, buffer_collection_info) =
        collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
    zx::Status::ok(status).expect("WaitForBuffersAllocated status");

    assert_eq!(buffer_collection_info.buffer_count, 1);
    assert!(buffer_collection_info.settings.has_image_format_constraints);
    assert_eq!(
        buffer_collection_info.settings.image_format_constraints.pixel_format.type_,
        fsysmem::PixelFormatType::Nv12
    );
    assert_eq!(buffer_collection_info.settings.image_format_constraints.color_spaces_count, 1);
    assert_eq!(
        buffer_collection_info.settings.image_format_constraints.color_space[0].type_,
        fsysmem::ColorSpaceType::Rec709
    );
}

#[cfg_attr(test, test)]
pub(crate) fn attach_lifetime_tracking_v1() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    collection.sync(INF).expect("collection Sync");

    const NUM_BUFFERS: usize = 3;
    const NUM_EVENTPAIRS: usize = NUM_BUFFERS + 3;
    let mut client = Vec::with_capacity(NUM_EVENTPAIRS);
    for i in 0..NUM_EVENTPAIRS {
        let (client_ep, server_ep) = zx::EventPair::create();
        collection.attach_lifetime_tracking(server_ep, i as u32).expect("AttachLifetimeTracking");
        client.push(client_ep);
    }

    nanosleep_duration(zx::MonotonicDuration::from_millis(500));

    let assert_eventpair_closed_state = |client_ep: &zx::EventPair,
                                         should_be_closed: bool,
                                         context: &str| {
        let deadline = if should_be_closed { INF } else { zx::MonotonicInstant::INFINITE_PAST };
        let pending_signals = match client_ep.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, deadline)
        {
            zx::WaitResult::Ok(signals) if should_be_closed => signals,
            zx::WaitResult::TimedOut(signals) if !should_be_closed => signals,
            other => panic!(
                "unexpected wait_one result ({context}, should_be_closed={should_be_closed}): {other:?}"
            ),
        };
        assert_eq!(
            pending_signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED),
            should_be_closed,
            "{context}"
        );
    };

    for (i, client_ep) in client.iter().enumerate() {
        // Buffers are not allocated yet, so lifetime tracking is pending, since we don't yet know
        // how many buffers there will be.
        assert_eventpair_closed_state(client_ep, false, &format!("before allocation i={i}"));
    }

    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints.min_buffer_count_for_camping = NUM_BUFFERS as u32;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 64 * 1024,
        max_size_bytes: 128 * 1024,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };
    debug_assert_eq!(constraints.image_format_constraints_count, 0);
    collection.set_constraints(true, &constraints).expect("SetConstraints");

    // Enough time to typically notice if server accidentally closes server 0..NUM_EVENTPAIRS-1.
    nanosleep_duration(zx::MonotonicDuration::from_millis(200));

    // Now that we've set constraints, allocation can happen, and `EVENTPAIR_PEER_CLOSED` should be
    // seen for eventpair(s) >= NUM_BUFFERS.
    for (i, client_ep) in client.iter().enumerate() {
        assert_eventpair_closed_state(
            client_ep,
            i >= NUM_BUFFERS,
            &format!("after SetConstraints i={i}"),
        );
    }

    let (status, mut info) =
        collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
    zx::Status::ok(status).expect("WaitForBuffersAllocated status");
    assert_eq!(info.buffer_count, NUM_BUFFERS as u32);

    // `EVENTPAIR_PEER_CLOSED` should be seen for eventpair(s) >= NUM_BUFFERS.
    for (i, client_ep) in client.iter().enumerate() {
        assert_eventpair_closed_state(
            client_ep,
            i >= NUM_BUFFERS,
            &format!("after WaitForBuffersAllocated i={i}"),
        );
    }

    let (attached_token_client, attached_token_server) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    collection.attach_token(u32::MAX, attached_token_server).expect("AttachToken");
    collection.sync(INF).expect("collection Sync after AttachToken");

    let (attached_collection_client, attached_collection_server) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let attached_collection = CollectionV1::new(attached_collection_client.into_channel());

    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");
    allocator
        .bind_shared_collection(attached_token_client, attached_collection_server)
        .expect("BindSharedCollection attached");
    attached_collection.sync(INF).expect("attached_collection Sync");

    let (attached_lifetime_client, attached_lifetime_server) = zx::EventPair::create();
    // With a buffers_remaining of 0, normally this would require 0 buffers remaining in the
    // LogicalBufferCollection to close attached_lifetime_server, but because we're about to force
    // logical allocation failure, it'll close as soon as we hit logical allocation failure for the
    // attached token. The logical allocation failure of the attached token doesn't impact
    // collection in any way.
    attached_collection
        .attach_lifetime_tracking(attached_lifetime_server, 0)
        .expect("attached_collection AttachLifetimeTracking");

    let mut attached_constraints = default_v1_constraints();
    attached_constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    // We won't be able to logically allocate, because original allocation didn't make room for this
    // buffer.
    attached_constraints.min_buffer_count_for_camping = 1;
    attached_constraints.has_buffer_memory_constraints = true;
    attached_constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 64 * 1024,
        max_size_bytes: 128 * 1024,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };
    debug_assert_eq!(attached_constraints.image_format_constraints_count, 0);
    attached_collection
        .set_constraints(true, &attached_constraints)
        .expect("attached_collection SetConstraints");

    let attached_pending_signals = attached_lifetime_client
        .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, INF)
        .to_result()
        .expect("wait_one attached_lifetime_client");
    assert!(attached_pending_signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));

    drop(collection);

    // `EVENTPAIR_PEER_CLOSED` should be seen for eventpair(s) >= NUM_BUFFERS.
    for (i, client_ep) in client.iter().enumerate() {
        assert_eventpair_closed_state(
            client_ep,
            i >= NUM_BUFFERS,
            &format!("after dropping collection i={i}"),
        );
    }

    for j in 0..NUM_BUFFERS {
        info.buffers[j].vmo = None;
        for (i, client_ep) in client[..NUM_BUFFERS].iter().enumerate() {
            assert_eventpair_closed_state(
                client_ep,
                i >= NUM_BUFFERS - (j + 1),
                &format!("after dropping buffer j={j} i={i}"),
            );
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn token_one_participant_with_image_constraints_v1() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints.min_buffer_count_for_camping = 3;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        // This min_size_bytes is intentionally too small to hold the min_coded_width and
        // min_coded_height in NV12 format.
        min_size_bytes: 64 * 1024,
        max_size_bytes: 128 * 1024,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };
    constraints.image_format_constraints_count = 1;
    let image_constraints = &mut constraints.image_format_constraints[0];
    image_constraints.pixel_format.type_ = fsysmem::PixelFormatType::Nv12;
    image_constraints.color_spaces_count = 1;
    image_constraints.color_space[0] =
        fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec709 };
    // The min dimensions intentionally imply a min size that's larger than
    // buffer_memory_constraints.min_size_bytes.
    image_constraints.min_coded_width = 256;
    image_constraints.max_coded_width = u32::MAX;
    image_constraints.min_coded_height = 256;
    image_constraints.max_coded_height = u32::MAX;
    image_constraints.min_bytes_per_row = 256;
    image_constraints.max_bytes_per_row = u32::MAX;
    image_constraints.max_coded_width_times_coded_height = u32::MAX;
    image_constraints.layers = 1;
    image_constraints.coded_width_divisor = 2;
    image_constraints.coded_height_divisor = 2;
    image_constraints.bytes_per_row_divisor = 2;
    image_constraints.start_offset_divisor = 2;
    image_constraints.display_width_divisor = 1;
    image_constraints.display_height_divisor = 1;

    collection.set_constraints(true, &constraints).expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let (status, buffer_collection_info) =
        collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
    zx::Status::ok(status).expect("WaitForBuffersAllocated status");

    assert_eq!(buffer_collection_info.buffer_count, 3);
    // The size should be sufficient for the whole NV12 frame, not just min_size_bytes.
    assert_eq!(buffer_collection_info.settings.buffer_settings.size_bytes, 64 * 1024 * 3 / 2);
    assert!(!buffer_collection_info.settings.buffer_settings.is_physically_contiguous);
    assert!(!buffer_collection_info.settings.buffer_settings.is_secure);
    assert_eq!(
        buffer_collection_info.settings.buffer_settings.coherency_domain,
        fsysmem::CoherencyDomain::Cpu
    );
    // We specified image_format_constraints so the result must also have
    // image_format_constraints.
    assert!(buffer_collection_info.settings.has_image_format_constraints);

    for (i, buffer) in buffer_collection_info.buffers.iter().enumerate() {
        if i < 3 {
            let vmo = buffer.vmo.as_ref().expect("expected valid VMO");
            let size_bytes = vmo.get_size().expect("vmo get_size");
            // The portion of the VMO the client can use is large enough to hold the min image size,
            // despite the min buffer size being smaller.
            assert!(
                buffer_collection_info.settings.buffer_settings.size_bytes >= 64 * 1024 * 3 / 2
            );
            // The vmo has room for the nominal size of the portion of the VMO the client can use.
            assert!(
                buffer.vmo_usable_start
                    + u64::from(buffer_collection_info.settings.buffer_settings.size_bytes)
                    <= size_bytes
            );
        } else {
            assert!(buffer.vmo.is_none());
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn min_buffer_count_v1() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints.min_buffer_count_for_camping = 3;
    constraints.min_buffer_count = 5;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 64 * 1024,
        max_size_bytes: 128 * 1024,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };
    debug_assert_eq!(constraints.image_format_constraints_count, 0);
    collection.set_constraints(true, &constraints).expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let (status, buffer_collection_info) =
        collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
    zx::Status::ok(status).expect("WaitForBuffersAllocated status");
    assert_eq!(buffer_collection_info.buffer_count, 5);
}

#[cfg_attr(test, test)]
pub(crate) fn buffer_name_v1() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    const SYSMEM_NAME: &str = "abcdefghijkl\0mnopqrstuvwxyz";
    const LOW_PRIO_NAME: &str = "low_pri";
    // Override default set in make_single_participant_collection_v1.
    collection.set_name(2_000_000, SYSMEM_NAME).expect("SetName high prio");
    collection.set_name(0, LOW_PRIO_NAME).expect("SetName low prio");

    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints.min_buffer_count = 1;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 4 * 1024,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
        ..default_v1_buffer_memory_constraints()
    };
    debug_assert_eq!(constraints.image_format_constraints_count, 0);
    collection.set_constraints(true, &constraints).expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let (status, buffer_collection_info) =
        collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
    zx::Status::ok(status).expect("WaitForBuffersAllocated status");

    assert_eq!(buffer_collection_info.buffer_count, 1);
    let vmo = buffer_collection_info.buffers[0].vmo.as_ref().expect("expected valid VMO");
    let mut vmo_name = [0xAAu8; zx::sys::ZX_MAX_NAME_LEN];
    // SAFETY: `vmo` is a valid VMO handle and `vmo_name` is a writable `ZX_MAX_NAME_LEN`-byte
    // buffer as required for `ZX_PROP_NAME`.
    let prop_status = unsafe {
        zx::sys::zx_object_get_property(
            vmo.raw_handle(),
            zx::sys::ZX_PROP_NAME,
            vmo_name.as_mut_ptr(),
            vmo_name.len(),
        )
    };
    zx::Status::ok(prop_status).expect("zx_object_get_property ZX_PROP_NAME");

    // Should be equal up to the first null, plus an index.
    let vmo_name_cstr =
        std::ffi::CStr::from_bytes_until_nul(&vmo_name).expect("vmo_name NUL-terminated");
    assert_eq!(vmo_name_cstr.to_str().expect("vmo_name UTF-8"), "abcdefghijkl:0");
    assert_eq!(vmo_name[zx::sys::ZX_MAX_NAME_LEN - 1], 0);
}

#[cfg_attr(test, test)]
pub(crate) fn no_token_v1() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");
    let (collection_client_end, collection_server_end) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection = CollectionV1::new(collection_client_end.into_channel());

    allocator
        .allocate_non_shared_collection(collection_server_end)
        .expect("AllocateNonSharedCollection");

    set_default_collection_name_v1(&collection, "");

    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    // Ask for display usage to encourage using the ram coherency domain.
    constraints.usage.display = fsysmem::DISPLAY_USAGE_LAYER;
    constraints.min_buffer_count_for_camping = 3;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 64 * 1024,
        max_size_bytes: 128 * 1024,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: true,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };
    debug_assert_eq!(constraints.image_format_constraints_count, 0);
    collection.set_constraints(true, &constraints).expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let (status, buffer_collection_info) =
        collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
    zx::Status::ok(status).expect("WaitForBuffersAllocated status");

    assert_eq!(buffer_collection_info.buffer_count, 3);
    assert_eq!(buffer_collection_info.settings.buffer_settings.size_bytes, 64 * 1024);
    assert!(!buffer_collection_info.settings.buffer_settings.is_physically_contiguous);
    assert!(!buffer_collection_info.settings.buffer_settings.is_secure);
    assert_eq!(
        buffer_collection_info.settings.buffer_settings.coherency_domain,
        fsysmem::CoherencyDomain::Ram
    );
    assert!(!buffer_collection_info.settings.has_image_format_constraints);

    for (i, buffer) in buffer_collection_info.buffers.iter().enumerate() {
        if i < 3 {
            let vmo = buffer.vmo.as_ref().expect("expected valid VMO");
            let size_bytes = vmo.get_size().expect("vmo get_size");
            assert_eq!(size_bytes, 64 * 1024);
        } else {
            assert!(buffer.vmo.is_none());
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn no_sync_v1() {
    let _serial = serial_test_lock();
    let allocator_1 = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let token_1 = TokenV1::new(token_client_1.into_channel());

    allocator_1.allocate_shared_collection(token_server_1).expect("AllocateSharedCollection");

    const ALLOCATOR_NAME: &str = "TestAllocator";
    allocator_1.set_debug_client_info(ALLOCATOR_NAME, 1).expect("allocator_1 SetDebugClientInfo");

    const CLIENT_NAME: &str = "TestClient";
    token_1.set_debug_client_info(CLIENT_NAME, 2).expect("token_1 SetDebugClientInfo");

    // Make another token so we can bind it and set a name on the collection. Keep `_collection_3`
    // alive until the end of the test so closing its channel doesn't prematurely fail the
    // collection.
    let _collection_3 = {
        let (token_client_3, token_server_3) =
            create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
        let (collection_client_3, collection_server_3) =
            create_endpoints::<fsysmem::BufferCollectionMarker>();

        token_1.duplicate(SAME_RIGHTS_U32, token_server_3).expect("token_1 Duplicate 3");
        token_1.sync(INF).expect("token_1 Sync");

        allocator_1
            .bind_shared_collection(token_client_3, collection_server_3)
            .expect("BindSharedCollection 3");
        let collection_3 = CollectionV1::new(collection_client_3.into_channel());

        const COLLECTION_NAME: &str = "TestCollection";
        collection_3.set_name(1, COLLECTION_NAME).expect("collection_3 SetName");
        collection_3
    };

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let token_2 = TokenV1::new(token_client_2.into_channel());

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_1 = CollectionV1::new(collection_client_1.into_channel());

    const CLIENT2_NAME: &str = "TestClient2";
    token_2.set_debug_client_info(CLIENT2_NAME, 3).expect("token_2 SetDebugClientInfo");

    // Close to prevent Sync on token_1 from failing later due to LogicalBufferCollection
    // failure caused by the token handle closing.
    token_2.close().expect("token_2 Close");

    allocator_1
        .bind_shared_collection(ClientEnd::new(token_2.into_channel()), collection_server_1)
        .expect("BindSharedCollection 1");

    // Duplicate has not been sent (or received) so this should fail.
    let sync_result = collection_1.sync(INF);
    assert_peer_closed(sync_result.expect_err("expected PEER_CLOSED from collection_1.sync"));

    // The duplicate/sync should print out an error message but succeed.
    token_1.duplicate(SAME_RIGHTS_U32, token_server_2).expect("token_1 Duplicate 2");
    token_1.sync(INF).expect("token_1 Sync 2");
}

#[cfg_attr(test, test)]
pub(crate) fn multiple_participants_v1() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let token_1 = TokenV1::new(token_client_1.into_channel());

    // Client 1 creates a token and new LogicalBufferCollection using AllocateSharedCollection().
    allocator.allocate_shared_collection(token_server_1).expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();

    // Client 1 duplicates its token and gives the duplicate to client 2 (this test is single proc,
    // so both clients are coming from this client process - normally the two clients would be in
    // separate processes with token_client_2 transferred to another participant).
    token_1.duplicate(SAME_RIGHTS_U32, token_server_2).expect("token_1 Duplicate 2");

    let (token_client_3, token_server_3) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();

    // Client 3 is used to test a participant that doesn't set any constraints and only wants a
    // notification that the allocation is done.
    token_1.duplicate(SAME_RIGHTS_U32, token_server_3).expect("token_1 Duplicate 3");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_1 = CollectionV1::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator
        .bind_shared_collection(ClientEnd::new(token_1.into_channel()), collection_server_1)
        .expect("BindSharedCollection 1");

    set_default_collection_name_v1(&collection_1, "");

    let mut constraints_1 = default_v1_constraints();
    constraints_1.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints_1.min_buffer_count_for_camping = 3;
    constraints_1.has_buffer_memory_constraints = true;
    constraints_1.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        // This min_size_bytes is intentionally too small to hold the min_coded_width and
        // min_coded_height in NV12 format.
        min_size_bytes: 64 * 1024,
        // Allow a max that's just large enough to accommodate the size implied
        // by the min frame size and PixelFormat.
        max_size_bytes: (512 * 512) * 3 / 2,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };
    constraints_1.image_format_constraints_count = 1;
    let image_constraints_1 = &mut constraints_1.image_format_constraints[0];
    image_constraints_1.pixel_format.type_ = fsysmem::PixelFormatType::Nv12;
    image_constraints_1.color_spaces_count = 1;
    image_constraints_1.color_space[0] =
        fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec709 };
    // The min dimensions intentionally imply a min size that's larger than
    // buffer_memory_constraints.min_size_bytes.
    image_constraints_1.min_coded_width = 256;
    image_constraints_1.max_coded_width = u32::MAX;
    image_constraints_1.min_coded_height = 256;
    image_constraints_1.max_coded_height = u32::MAX;
    image_constraints_1.min_bytes_per_row = 256;
    image_constraints_1.max_bytes_per_row = u32::MAX;
    image_constraints_1.max_coded_width_times_coded_height = u32::MAX;
    image_constraints_1.layers = 1;
    image_constraints_1.coded_width_divisor = 2;
    image_constraints_1.coded_height_divisor = 2;
    image_constraints_1.bytes_per_row_divisor = 2;
    image_constraints_1.start_offset_divisor = 2;
    image_constraints_1.display_width_divisor = 1;
    image_constraints_1.display_height_divisor = 1;

    // Start with constraints_2 a copy of constraints_1. There are no handles
    // in the constraints struct so a copy is fine here.
    let mut constraints_2 = constraints_1;
    // Modify constraints_2 to require double the width and height.
    constraints_2.image_format_constraints[0].min_coded_width = 512;
    constraints_2.image_format_constraints[0].min_coded_height = 512;

    collection_1.set_constraints(true, &constraints_1).expect("collection_1 SetConstraints");

    // Client 2 connects to sysmem separately.
    let allocator_2 = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1 2");

    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_2 = CollectionV1::new(collection_client_2.into_channel());

    // Just because we can, perform this sync as late as possible, just before the
    // BindSharedCollection() via allocator_2. Without this Sync(), the BindSharedCollection()
    // might arrive at the server before the Duplicate() that delivered the server end of
    // token_client_2 to sysmem, which would cause sysmem to not recognize the token.
    collection_1.sync(INF).expect("collection_1 Sync");

    // Exercise repeated FIDL round-trip churn on `collection_1` while its constraints are held
    // before the remaining participants bind and set constraints.
    const CHURN_COUNT: u32 = 256 * 2;
    for _ in 0..CHURN_COUNT {
        collection_1.sync(INF).expect("collection_1 churn Sync");
    }

    assert!(!token_client_2.channel().is_invalid());
    allocator_2
        .bind_shared_collection(token_client_2, collection_server_2)
        .expect("BindSharedCollection 2");

    let (collection_client_3, collection_server_3) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_3 = CollectionV1::new(collection_client_3.into_channel());

    assert!(!token_client_3.channel().is_invalid());
    allocator_2
        .bind_shared_collection(token_client_3, collection_server_3)
        .expect("BindSharedCollection 3");

    let empty_constraints = default_v1_constraints();
    collection_3.set_constraints(false, &empty_constraints).expect("collection_3 SetConstraints");

    // Not all constraints have been input, so the buffers haven't been allocated yet.
    assert_eq!(
        collection_1.check_buffers_allocated(INF).expect("check_result_1"),
        zx::Status::UNAVAILABLE.into_raw()
    );
    assert_eq!(
        collection_2.check_buffers_allocated(INF).expect("check_result_2"),
        zx::Status::UNAVAILABLE.into_raw()
    );

    collection_2.set_constraints(true, &constraints_2).expect("collection_2 SetConstraints");

    // Only after both participants (both clients) have SetConstraints() will
    // the allocation be successful.

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let (status_1, mut buffer_collection_info_1) =
        collection_1.wait_for_buffers_allocated(INF).expect("collection_1 WaitForBuffersAllocated");
    zx::Status::ok(status_1).expect("collection_1 WaitForBuffersAllocated status");

    zx::Status::ok(collection_1.check_buffers_allocated(INF).expect("check_result_allocated_1"))
        .expect("check_result_allocated_1 status");
    zx::Status::ok(collection_2.check_buffers_allocated(INF).expect("check_result_allocated_2"))
        .expect("check_result_allocated_2 status");

    let (status_2, mut buffer_collection_info_2) =
        collection_2.wait_for_buffers_allocated(INF).expect("collection_2 WaitForBuffersAllocated");
    zx::Status::ok(status_2).expect("collection_2 WaitForBuffersAllocated status");

    let (status_3, buffer_collection_info_3) =
        collection_3.wait_for_buffers_allocated(INF).expect("collection_3 WaitForBuffersAllocated");
    zx::Status::ok(status_3).expect("collection_3 WaitForBuffersAllocated status");

    // buffer_collection_info_1 and buffer_collection_info_2 should be exactly equal except their
    // non-zero handle values, which should be different. We verify the handle values then check
    // that the structs are exactly the same with handle values cleared out.
    for ((b1, b2), b3) in buffer_collection_info_1
        .buffers
        .iter()
        .zip(buffer_collection_info_2.buffers.iter())
        .zip(buffer_collection_info_3.buffers.iter())
    {
        assert_eq!(b1.vmo.is_some(), b2.vmo.is_some());
        if let (Some(v1), Some(v2)) = (&b1.vmo, &b2.vmo) {
            // The handle values must be different.
            assert_ne!(v1.raw_handle(), v2.raw_handle());
            // For now, the koid(s) are expected to be equal. This is not a fundamental check, in
            // that sysmem could legitimately change in future to vend separate child VMOs (of the
            // same portion of a non-copy-on-write parent VMO) to the two participants and that
            // would still be potentially valid overall.
            assert_eq!(v1.koid().expect("v1 koid"), v2.koid().expect("v2 koid"));
        }

        // Buffer collection 3 passed false to SetConstraints(), so we get no VMOs.
        assert!(b3.vmo.is_none());
    }

    // Verify that buffer_collection_info_1 paid attention to constraints_2, and
    // that buffer_collection_info_2 makes sense.

    // Because each specified min_buffer_count_for_camping 3, and each
    // participant camping count adds together since they camp independently.
    assert_eq!(buffer_collection_info_1.buffer_count, 6);
    // The size should be sufficient for the whole NV12 frame, not just
    // min_size_bytes. In other words, the portion of the VMO the client can
    // use is large enough to hold the min image size, despite the min buffer
    // size being smaller.
    assert!(buffer_collection_info_1.settings.buffer_settings.size_bytes >= (512 * 512) * 3 / 2);
    assert!(!buffer_collection_info_1.settings.buffer_settings.is_physically_contiguous);
    assert!(!buffer_collection_info_1.settings.buffer_settings.is_secure);
    // We specified image_format_constraints so the result must also have
    // image_format_constraints.
    assert!(buffer_collection_info_1.settings.has_image_format_constraints);

    let size_bytes_setting_1 =
        u64::from(buffer_collection_info_1.settings.buffer_settings.size_bytes);
    let size_bytes_setting_2 =
        u64::from(buffer_collection_info_2.settings.buffer_settings.size_bytes);
    for (i, (b1, b2)) in buffer_collection_info_1
        .buffers
        .iter_mut()
        .zip(buffer_collection_info_2.buffers.iter_mut())
        .enumerate()
    {
        if i < 6 {
            let v1 = b1.vmo.as_ref().expect("expected valid VMO 1");
            let v2 = b2.vmo.as_ref().expect("expected valid VMO 2");

            let size_bytes_1 = v1.get_size().expect("v1 get_size");
            let size_bytes_2 = v2.get_size().expect("v2 get_size");

            // The vmo has room for the nominal size of the portion of the VMO the client can use.
            // These checks should pass even if sysmem were to vend different child VMOs to the two
            // participants.
            assert!(b1.vmo_usable_start + size_bytes_setting_1 <= size_bytes_1);
            assert!(b2.vmo_usable_start + size_bytes_setting_2 <= size_bytes_2);

            // Clear out vmo handles for comparison below.
            b1.vmo = None;
            b2.vmo = None;
        } else {
            assert!(b1.vmo.is_none());
            assert!(b2.vmo.is_none());
        }
    }

    // Check that buffer_collection_info_1 and buffer_collection_info_2 are consistent.
    assert_eq!(buffer_collection_info_1, buffer_collection_info_2);

    // Check that buffer_collection_info_1 and buffer_collection_info_3 are consistent, except for
    // the vmos.
    assert_eq!(buffer_collection_info_1, buffer_collection_info_3);

    // Close to ensure grabbing null constraints from a closed collection doesn't crash.
    collection_3.close().expect("collection_3 Close");
}

// Exercises format modifier negotiation across multiple modifiers and participants.
#[cfg_attr(test, test)]
pub(crate) fn complicated_format_modifiers_v1() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let token_1 = TokenV1::new(token_client_1.into_channel());

    allocator.allocate_shared_collection(token_server_1).expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();

    token_1.duplicate(SAME_RIGHTS_U32, token_server_2).expect("token_1 Duplicate");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_1 = CollectionV1::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator
        .bind_shared_collection(ClientEnd::new(token_1.into_channel()), collection_server_1)
        .expect("BindSharedCollection 1");

    set_default_collection_name_v1(&collection_1, "");

    let mut constraints_1 = default_v1_constraints();
    constraints_1.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints_1.min_buffer_count_for_camping = 1;

    const FORMAT_MODIFIERS: [u64; 4] = [
        fsysmem::FORMAT_MODIFIER_LINEAR,
        fsysmem::FORMAT_MODIFIER_INTEL_I915_X_TILED,
        fsysmem::FORMAT_MODIFIER_ARM_AFBC_16_X16_SPLIT_BLOCK_SPARSE_YUV_TE_TILED_HEADER,
        fsysmem::FORMAT_MODIFIER_ARM_AFBC_16_X16_TE,
    ];
    constraints_1.image_format_constraints_count = FORMAT_MODIFIERS.len() as u32;

    for (i, (image_constraints_1, &modifier)) in
        constraints_1.image_format_constraints.iter_mut().zip(FORMAT_MODIFIERS.iter()).enumerate()
    {
        image_constraints_1.pixel_format.type_ = if i < 2 {
            fsysmem::PixelFormatType::R8G8B8A8
        } else {
            fsysmem::PixelFormatType::Bgra32
        };
        image_constraints_1.pixel_format.has_format_modifier = true;
        image_constraints_1.pixel_format.format_modifier.value = modifier;
        image_constraints_1.color_spaces_count = 1;
        image_constraints_1.color_space[0] =
            fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Srgb };
    }

    // Start with constraints_2 a copy of constraints_1. There are no handles
    // in the constraints struct so a copy is fine here.
    let mut constraints_2 = constraints_1;

    for image_constraints_2 in &mut constraints_2.image_format_constraints
        [..constraints_2.image_format_constraints_count as usize]
    {
        // Modify constraints_2 to require nonzero image dimensions.
        image_constraints_2.required_max_coded_height = 512;
        image_constraints_2.required_max_coded_width = 512;
    }

    collection_1.set_constraints(true, &constraints_1).expect("collection_1 SetConstraints");

    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_2 = CollectionV1::new(collection_client_2.into_channel());

    collection_1.sync(INF).expect("collection_1 Sync");

    assert!(!token_client_2.channel().is_invalid());
    allocator
        .bind_shared_collection(token_client_2, collection_server_2)
        .expect("BindSharedCollection 2");

    collection_2.set_constraints(true, &constraints_2).expect("collection_2 SetConstraints");

    // Only after both participants (both clients) have SetConstraints() will
    // the allocation be successful.
    //
    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let (status_1, _) =
        collection_1.wait_for_buffers_allocated(INF).expect("collection_1 WaitForBuffersAllocated");
    zx::Status::ok(status_1).expect("collection_1 WaitForBuffersAllocated status");
}

#[cfg_attr(test, test)]
pub(crate) fn multiple_participants_colorspace_ranking_v1() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let token_1 = TokenV1::new(token_client_1.into_channel());

    allocator.allocate_shared_collection(token_server_1).expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();

    token_1.duplicate(SAME_RIGHTS_U32, token_server_2).expect("token_1 Duplicate");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_1 = CollectionV1::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator
        .bind_shared_collection(ClientEnd::new(token_1.into_channel()), collection_server_1)
        .expect("BindSharedCollection 1");

    set_default_collection_name_v1(&collection_1, "");

    let mut constraints_1 = default_v1_constraints();
    constraints_1.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints_1.min_buffer_count_for_camping = 1;
    constraints_1.has_buffer_memory_constraints = true;
    constraints_1.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 64 * 1024,
        max_size_bytes: 128 * 1024,
        cpu_domain_supported: true,
        ..default_v1_buffer_memory_constraints()
    };
    constraints_1.image_format_constraints_count = 1;
    let image_constraints_1 = &mut constraints_1.image_format_constraints[0];
    image_constraints_1.pixel_format.type_ = fsysmem::PixelFormatType::Nv12;
    image_constraints_1.color_spaces_count = 3;
    image_constraints_1.color_space[0] =
        fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec601Pal };
    image_constraints_1.color_space[1] =
        fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec601PalFullRange };
    image_constraints_1.color_space[2] =
        fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec709 };

    // Start with constraints_2 a copy of constraints_1. There are no handles
    // in the constraints struct so a copy is fine here.
    let mut constraints_2 = constraints_1;
    let image_constraints_2 = &mut constraints_2.image_format_constraints[0];
    image_constraints_2.color_spaces_count = 2;
    image_constraints_2.color_space[0] =
        fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec601PalFullRange };
    image_constraints_2.color_space[1] =
        fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec709 };

    collection_1.set_constraints(true, &constraints_1).expect("collection_1 SetConstraints");

    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_2 = CollectionV1::new(collection_client_2.into_channel());

    collection_1.sync(INF).expect("collection_1 Sync");

    assert!(!token_client_2.channel().is_invalid());
    allocator
        .bind_shared_collection(token_client_2, collection_server_2)
        .expect("BindSharedCollection 2");

    collection_2.set_constraints(true, &constraints_2).expect("collection_2 SetConstraints");

    // Both collections should yield the same results.
    let check_allocation_results = |allocation_result: Result<
        (i32, fsysmem::BufferCollectionInfo2),
        fidl::Error,
    >| {
        let (status, buffer_collection_info) = allocation_result.expect("WaitForBuffersAllocated");
        zx::Status::ok(status).expect("WaitForBuffersAllocated status");

        assert_eq!(buffer_collection_info.buffer_count, 2);
        assert!(buffer_collection_info.settings.has_image_format_constraints);
        assert_eq!(
            buffer_collection_info.settings.image_format_constraints.pixel_format.type_,
            fsysmem::PixelFormatType::Nv12
        );
        assert_eq!(buffer_collection_info.settings.image_format_constraints.color_spaces_count, 1);
        assert_eq!(
            buffer_collection_info.settings.image_format_constraints.color_space[0].type_,
            fsysmem::ColorSpaceType::Rec709
        );
    };

    check_allocation_results(collection_1.wait_for_buffers_allocated(INF));
    check_allocation_results(collection_2.wait_for_buffers_allocated(INF));
}

// Regression-avoidance test for https://fxbug.dev/42139125:
//  * One client with two NV12 ImageFormatConstraints, one with rec601, one with rec709
//  * One client with NV12 ImageFormatConstraints with rec709.
//  * Scrambled ordering of which constraints get processed first, but deterministically check each
//    client going first in the first couple iterations.
#[cfg_attr(test, test)]
pub(crate) fn multiple_participants_two_image_format_constraints_same_pixel_format_compatible_colorspaces_v1()
 {
    let _serial = serial_test_lock();
    // Multiple iterations to try to repro https://fxbug.dev/42139125, in case it comes back. This
    // should be at least 2 to check both orderings with two clients.
    let clean_failure_seen_count = AtomicU32::new(0);
    const CLEAN_FAILURE_SEEN_GOAL: u32 = 15;
    const MAX_ITERATIONS: u32 = 50;
    let mut iteration = 0;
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
        let clients = create_clients_v1(NUM_CLIENTS);

        fn build_constraints(include_rec601: bool) -> fsysmem::BufferCollectionConstraints {
            let mut constraints = default_v1_constraints();
            constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
            constraints.min_buffer_count_for_camping = 1;
            constraints.has_buffer_memory_constraints = true;
            constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
                min_size_bytes: zx::system_get_page_size(),
                max_size_bytes: 0, // logically not set
                cpu_domain_supported: true,
                ..default_v1_buffer_memory_constraints()
            };
            constraints.image_format_constraints_count = if include_rec601 { 2 } else { 1 };
            let mut image_constraints_index = 0usize;
            if include_rec601 {
                let image_constraints =
                    &mut constraints.image_format_constraints[image_constraints_index];
                image_constraints.pixel_format.type_ = fsysmem::PixelFormatType::Nv12;
                image_constraints.color_spaces_count = 1;
                image_constraints.color_space[0] =
                    fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec601Ntsc };
                image_constraints_index += 1;
            }
            let image_constraints =
                &mut constraints.image_format_constraints[image_constraints_index];
            image_constraints.pixel_format.type_ = fsysmem::PixelFormatType::Nv12;
            image_constraints.color_spaces_count = 1;
            image_constraints.color_space[0] =
                fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec709 };
            constraints
        }

        // Both collections should yield the same results.
        let check_allocation_results = |status: i32| {
            assert_eq!(status, zx::Status::NOT_SUPPORTED.into_raw());
            clean_failure_seen_count.fetch_add(1, Ordering::SeqCst);
        };

        let ready_thread_count = AtomicU32::new(0);
        let step_0 = AtomicBool::new(false);
        std::thread::scope(|s| {
            let mut client_threads = Vec::with_capacity(NUM_CLIENTS as usize);
            for (which_client, client) in clients.into_iter().enumerate() {
                let ready_thread_count = &ready_thread_count;
                let step_0 = &step_0;
                let check_allocation_results = &check_allocation_results;
                client_threads.push(s.spawn(move || {
                    let mut prng = rand::rng();
                    ready_thread_count.fetch_add(1, Ordering::SeqCst);
                    while !step_0.load(Ordering::SeqCst) {
                        // spin-wait
                        std::hint::spin_loop();
                    }
                    // randomize the continuation timing
                    nanosleep_duration(zx::MonotonicDuration::from_micros(
                        prng.random_range(0i64..50),
                    ));
                    if let Err(err) =
                        client.set_constraints(true, &build_constraints(which_client % 2 == 0))
                    {
                        assert_peer_closed(err);
                        return;
                    }
                    // randomize the continuation timing
                    nanosleep_duration(zx::MonotonicDuration::from_micros(
                        prng.random_range(0i64..50),
                    ));
                    match client.wait_for_buffers_allocated(INF) {
                        Err(err) => {
                            assert_peer_closed(err);
                        }
                        Ok((status, _)) => {
                            check_allocation_results(status);
                        }
                    }
                }));
            }

            while ready_thread_count.load(Ordering::SeqCst) != NUM_CLIENTS {
                // spin wait
                std::hint::spin_loop();
            }

            step_0.store(true, Ordering::SeqCst);

            for thread in client_threads {
                thread.join().expect("client thread panicked");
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
pub(crate) fn duplicate_sync_v1() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let token_1 = TokenV1::new(token_client_1.into_channel());

    allocator.allocate_shared_collection(token_server_1).expect("AllocateSharedCollection");

    let rights_attenuation_masks = [zx::Rights::SAME_RIGHTS];
    let mut duplicate_tokens =
        token_1.duplicate_sync(&rights_attenuation_masks, INF).expect("token_1 DuplicateSync");
    assert_eq!(duplicate_tokens.len(), 1);
    let token_client_2 = duplicate_tokens.remove(0);

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_1 = CollectionV1::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator
        .bind_shared_collection(ClientEnd::new(token_1.into_channel()), collection_server_1)
        .expect("BindSharedCollection 1");

    set_default_collection_name_v1(&collection_1, "");

    let mut constraints_1 = default_v1_constraints();
    constraints_1.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints_1.min_buffer_count_for_camping = 1;
    constraints_1.has_buffer_memory_constraints = true;
    constraints_1.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 64 * 1024,
        cpu_domain_supported: true,
        ..default_v1_buffer_memory_constraints()
    };

    // Start with constraints_2..4 copies of constraints_1. There are no handles
    // in the constraints struct so copies are fine here.
    let constraints_2 = constraints_1;
    let constraints_3 = constraints_1;
    let constraints_4 = constraints_1;

    collection_1.set_constraints(true, &constraints_1).expect("collection_1 SetConstraints");

    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_2 = CollectionV1::new(collection_client_2.into_channel());

    let token_2 = TokenV1::new(token_client_2.into_channel());
    // Remove write from last token.
    let rights_attenuation_masks_2 =
        [zx::Rights::SAME_RIGHTS, zx::Rights::VMO_DEFAULT - zx::Rights::WRITE];
    let mut duplicate_tokens_2 =
        token_2.duplicate_sync(&rights_attenuation_masks_2, INF).expect("token_2 DuplicateSync");
    assert_eq!(duplicate_tokens_2.len(), 2);

    assert!(!token_2.as_channel().is_invalid());
    allocator
        .bind_shared_collection(ClientEnd::new(token_2.into_channel()), collection_server_2)
        .expect("BindSharedCollection 2");

    collection_2.set_constraints(true, &constraints_2).expect("collection_2 SetConstraints");

    let (collection_client_3, collection_server_3) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_3 = CollectionV1::new(collection_client_3.into_channel());

    let (collection_client_4, collection_server_4) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_4 = CollectionV1::new(collection_client_4.into_channel());

    let token_client_3 = duplicate_tokens_2.remove(0);
    let token_client_4 = duplicate_tokens_2.remove(0);

    assert!(!token_client_3.channel().is_invalid());
    allocator
        .bind_shared_collection(token_client_3, collection_server_3)
        .expect("BindSharedCollection 3");

    assert!(!token_client_4.channel().is_invalid());
    allocator
        .bind_shared_collection(token_client_4, collection_server_4)
        .expect("BindSharedCollection 4");

    collection_3.set_constraints(true, &constraints_3).expect("collection_3 SetConstraints");
    collection_4.set_constraints(true, &constraints_4).expect("collection_4 SetConstraints");

    // Only after all participants have SetConstraints() will
    // the allocation be successful.
    //
    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let (status_1, _) =
        collection_1.wait_for_buffers_allocated(INF).expect("collection_1 WaitForBuffersAllocated");
    zx::Status::ok(status_1).expect("collection_1 WaitForBuffersAllocated status");

    let (status_3, info_3) =
        collection_3.wait_for_buffers_allocated(INF).expect("collection_3 WaitForBuffersAllocated");
    zx::Status::ok(status_3).expect("collection_3 WaitForBuffersAllocated status");

    let (status_4, info_4) =
        collection_4.wait_for_buffers_allocated(INF).expect("collection_4 WaitForBuffersAllocated");
    zx::Status::ok(status_4).expect("collection_4 WaitForBuffersAllocated status");

    // Check rights.
    let basic_info_3 = info_3.buffers[0]
        .vmo
        .as_ref()
        .expect("expected valid VMO 3")
        .basic_info()
        .expect("vmo 3 basic_info");
    assert_eq!(basic_info_3.rights & zx::Rights::WRITE, zx::Rights::WRITE);

    let basic_info_4 = info_4.buffers[0]
        .vmo
        .as_ref()
        .expect("expected valid VMO 4")
        .basic_info()
        .expect("vmo 4 basic_info");
    assert_eq!(basic_info_4.rights & zx::Rights::WRITE, zx::Rights::NONE);
}

#[cfg_attr(test, test)]
pub(crate) fn close_with_outstanding_wait_v1() {
    let _serial = serial_test_lock();
    let allocator_1 = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let token_1 = TokenV1::new(token_client_1.into_channel());

    allocator_1.allocate_shared_collection(token_server_1).expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();

    token_1.duplicate(SAME_RIGHTS_U32, token_server_2).expect("token_1 Duplicate");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_1 = CollectionV1::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator_1
        .bind_shared_collection(ClientEnd::new(token_1.into_channel()), collection_server_1)
        .expect("BindSharedCollection 1");

    let mut constraints_1 = default_v1_constraints();
    constraints_1.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints_1.min_buffer_count_for_camping = 1;
    constraints_1.image_format_constraints_count = 1;

    let image_constraints_1 = &mut constraints_1.image_format_constraints[0];
    image_constraints_1.pixel_format.type_ = fsysmem::PixelFormatType::R8G8B8A8;
    image_constraints_1.pixel_format.has_format_modifier = true;
    image_constraints_1.pixel_format.format_modifier.value = fsysmem::FORMAT_MODIFIER_LINEAR;
    image_constraints_1.color_spaces_count = 1;
    image_constraints_1.color_space[0] =
        fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Srgb };

    collection_1.set_constraints(true, &constraints_1).expect("collection_1 SetConstraints");

    std::thread::scope(|s| {
        let wait_thread = s.spawn(|| {
            let allocate_result_1 = collection_1.wait_for_buffers_allocated(INF);
            assert_peer_closed(allocate_result_1.expect_err("expected PEER_CLOSED"));
        });

        // Try to wait until the wait has been processed by the server.
        nanosleep_duration(zx::MonotonicDuration::from_seconds(5));

        let (collection_client_2, collection_server_2) =
            create_endpoints::<fsysmem::BufferCollectionMarker>();
        let collection_2 = CollectionV1::new(collection_client_2.into_channel());

        collection_1.sync(INF).expect("collection_1 Sync");

        assert!(!token_client_2.channel().is_invalid());
        allocator_1
            .bind_shared_collection(token_client_2, collection_server_2)
            .expect("BindSharedCollection 2");

        drop(collection_2);

        wait_thread.join().expect("wait_thread panicked");
    });

    verify_connectivity_v1(&allocator_1).expect("verify_connectivity_v1");
}

#[cfg_attr(test, test)]
pub(crate) fn constraints_retained_beyond_clean_close_v1() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let token_1 = TokenV1::new(token_client_1.into_channel());

    // Client 1 creates a token and new LogicalBufferCollection using AllocateSharedCollection().
    allocator.allocate_shared_collection(token_server_1).expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();

    // Client 1 duplicates its token and gives the duplicate to client 2 (this test is single proc,
    // so both clients are coming from this client process - normally the two clients would be in
    // separate processes with token_client_2 transferred to another participant).
    token_1.duplicate(SAME_RIGHTS_U32, token_server_2).expect("token_1 Duplicate");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_1 = CollectionV1::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator
        .bind_shared_collection(ClientEnd::new(token_1.into_channel()), collection_server_1)
        .expect("BindSharedCollection 1");

    set_default_collection_name_v1(&collection_1, "");

    let mut constraints_1 = default_v1_constraints();
    constraints_1.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints_1.min_buffer_count_for_camping = 2;
    constraints_1.has_buffer_memory_constraints = true;
    constraints_1.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 64 * 1024,
        max_size_bytes: 64 * 1024,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };

    // constraints_2 is just a copy of constraints_1 - since both participants
    // specify min_buffer_count_for_camping 2, the total number of allocated
    // buffers will be 4. There are no handles in the constraints struct so a
    // copy is fine here.
    let constraints_2 = constraints_1;
    assert_eq!(constraints_2.min_buffer_count_for_camping, 2);

    collection_1.set_constraints(true, &constraints_1).expect("collection_1 SetConstraints");

    // Client 2 connects to sysmem separately.
    let allocator_2 = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1 2");

    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_2 = CollectionV1::new(collection_client_2.into_channel());

    // Just because we can, perform this sync as late as possible, just before the
    // BindSharedCollection() via allocator_2. Without this Sync(), the BindSharedCollection()
    // might arrive at the server before the Duplicate() that delivered the server end of
    // token_client_2 to sysmem, which would cause sysmem to not recognize the token.
    collection_1.sync(INF).expect("collection_1 Sync");

    // Client 1 will now do a clean Close(), but client 1's constraints will be
    // retained by the LogicalBufferCollection.
    collection_1.close().expect("collection_1 Close");
    // Close client 1's channel.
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
        .bind_shared_collection(token_client_2, collection_server_2)
        .expect("BindSharedCollection 2");

    set_default_collection_name_v1(&collection_2, "");

    // Not all constraints have been input (client 2 hasn't SetConstraints()
    // yet), so the buffers haven't been allocated yet.
    assert_eq!(
        collection_2.check_buffers_allocated(INF).expect("check_result_2"),
        zx::Status::UNAVAILABLE.into_raw()
    );

    collection_2.set_constraints(true, &constraints_2).expect("collection_2 SetConstraints");

    // Now that client 2 has SetConstraints(), the allocation will proceed, with
    // client 1's constraints included despite client 1 having done a clean Close().
    let (status_2, info_2) =
        collection_2.wait_for_buffers_allocated(INF).expect("collection_2 WaitForBuffersAllocated");
    zx::Status::ok(status_2).expect("collection_2 WaitForBuffersAllocated status");

    // The fact that this is 4 instead of 2 proves that client 1's constraints
    // were taken into account.
    assert_eq!(info_2.buffer_count, 4);
}

#[cfg_attr(test, test)]
pub(crate) fn heap_constraints_v1() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    let mut constraints = default_v1_constraints();
    constraints.usage.vulkan = fsysmem::VULKAN_USAGE_TRANSFER_DST;
    constraints.min_buffer_count_for_camping = 1;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 4 * 1024,
        max_size_bytes: 4 * 1024,
        physically_contiguous_required: true,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: false,
        inaccessible_domain_supported: true,
        heap_permitted_count: 1,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };

    collection.set_constraints(true, &constraints).expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let (status, info) =
        collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
    zx::Status::ok(status).expect("WaitForBuffersAllocated status");
    assert_eq!(info.buffer_count, 1);
    assert_eq!(
        info.settings.buffer_settings.coherency_domain,
        fsysmem::CoherencyDomain::Inaccessible
    );
    assert_eq!(info.settings.buffer_settings.heap, fsysmem::HeapType::SystemRam);
    assert!(info.settings.buffer_settings.is_physically_contiguous);
}

#[cfg_attr(test, test)]
pub(crate) fn cpu_usage_and_inaccessible_domain_fails_v1() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints.min_buffer_count_for_camping = 1;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 4 * 1024,
        max_size_bytes: 4 * 1024,
        physically_contiguous_required: true,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: false,
        inaccessible_domain_supported: true,
        heap_permitted_count: 1,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };

    collection.set_constraints(true, &constraints).expect("SetConstraints");

    let allocate_result = collection.wait_for_buffers_allocated(INF);
    // usage.cpu != 0 && inaccessible_domain_supported is expected to result in failure to
    // allocate.
    assert!(allocate_result.is_err(), "expected allocation failure, got {allocate_result:?}");
}

#[cfg_attr(test, test)]
pub(crate) fn system_ram_heap_supports_all_domains_v1() {
    let _serial = serial_test_lock();
    let domains = [
        fsysmem::CoherencyDomain::Cpu,
        fsysmem::CoherencyDomain::Ram,
        fsysmem::CoherencyDomain::Inaccessible,
    ];

    for domain in domains {
        let collection =
            make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

        let mut constraints = default_v1_constraints();
        constraints.usage.vulkan = fsysmem::VULKAN_IMAGE_USAGE_TRANSFER_DST;
        constraints.min_buffer_count_for_camping = 1;
        constraints.has_buffer_memory_constraints = true;
        constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
            min_size_bytes: 4 * 1024,
            max_size_bytes: 4 * 1024,
            physically_contiguous_required: true,
            secure_required: false,
            ram_domain_supported: domain == fsysmem::CoherencyDomain::Ram,
            cpu_domain_supported: domain == fsysmem::CoherencyDomain::Cpu,
            inaccessible_domain_supported: domain == fsysmem::CoherencyDomain::Inaccessible,
            heap_permitted_count: 1,
            heap_permitted: [fsysmem::HeapType::SystemRam; 32],
        };
        collection.set_constraints(true, &constraints).expect("SetConstraints");

        let (status, info) = collection.wait_for_buffers_allocated(INF).unwrap_or_else(|e| {
            panic!("Failed Allocate(): domain supported = {domain:?}, err = {e:?}")
        });
        zx::Status::ok(status).unwrap_or_else(|s| {
            panic!("Failed Allocate(): domain supported = {domain:?}, status = {s}")
        });

        assert_eq!(
            domain, info.settings.buffer_settings.coherency_domain,
            "Coherency domain doesn't match constraints"
        );
    }
}

#[cfg_attr(test, test)]
pub(crate) fn required_size_v1() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints.min_buffer_count_for_camping = 1;
    constraints.has_buffer_memory_constraints = false;
    constraints.image_format_constraints_count = 1;
    let image_constraints = &mut constraints.image_format_constraints[0];
    image_constraints.pixel_format.type_ = fsysmem::PixelFormatType::Nv12;
    image_constraints.color_spaces_count = 1;
    image_constraints.color_space[0] =
        fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec709 };
    image_constraints.min_coded_width = 256;
    image_constraints.max_coded_width = u32::MAX;
    image_constraints.min_coded_height = 256;
    image_constraints.max_coded_height = u32::MAX;
    image_constraints.min_bytes_per_row = 256;
    image_constraints.max_bytes_per_row = u32::MAX;
    image_constraints.max_coded_width_times_coded_height = u32::MAX;
    image_constraints.layers = 1;
    image_constraints.coded_width_divisor = 1;
    image_constraints.coded_height_divisor = 1;
    image_constraints.bytes_per_row_divisor = 1;
    image_constraints.start_offset_divisor = 1;
    image_constraints.display_width_divisor = 1;
    image_constraints.display_height_divisor = 1;
    image_constraints.required_max_coded_width = 512;
    image_constraints.required_max_coded_height = 1024;

    collection.set_constraints(true, &constraints).expect("SetConstraints");

    let (status, info) =
        collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
    zx::Status::ok(status).expect("WaitForBuffersAllocated status");

    let vmo_size =
        info.buffers[0].vmo.as_ref().expect("expected valid VMO").get_size().expect("vmo get_size");

    // The buffer must be able to hold an image that's at least 512x1024 NV12, due to the required
    // max sizes above.
    assert!(1024 * 512 * 3 / 2 <= vmo_size);
}

// min_bytes_per_row should account for the bytes_per_row_divisor.
#[cfg_attr(test, test)]
pub(crate) fn bytes_per_row_min_row_v1() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints.min_buffer_count_for_camping = 1;
    constraints.has_buffer_memory_constraints = false;
    constraints.image_format_constraints_count = 1;
    let image_constraints = &mut constraints.image_format_constraints[0];
    image_constraints.pixel_format.type_ = fsysmem::PixelFormatType::R8G8B8A8;
    image_constraints.color_spaces_count = 1;
    image_constraints.color_space[0] = fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Srgb };
    image_constraints.min_coded_width = 254;
    image_constraints.max_coded_width = u32::MAX;
    image_constraints.min_coded_height = 256;
    image_constraints.max_coded_height = u32::MAX;
    image_constraints.min_bytes_per_row = 256;
    image_constraints.max_bytes_per_row = u32::MAX;
    image_constraints.max_coded_width_times_coded_height = u32::MAX;
    image_constraints.layers = 1;
    image_constraints.coded_width_divisor = 1;
    image_constraints.coded_height_divisor = 1;
    const BYTES_PER_ROW_DIVISOR: u32 = 64;
    image_constraints.bytes_per_row_divisor = BYTES_PER_ROW_DIVISOR;
    image_constraints.start_offset_divisor = 1;
    image_constraints.display_width_divisor = 1;
    image_constraints.display_height_divisor = 1;
    image_constraints.required_max_coded_width = 512;
    image_constraints.required_max_coded_height = 1024;

    collection.set_constraints(true, &constraints).expect("SetConstraints");

    let (status, info) =
        collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
    zx::Status::ok(status).expect("WaitForBuffersAllocated status");

    let out_constraints = &info.settings.image_format_constraints;
    assert_eq!(
        out_constraints.min_bytes_per_row % BYTES_PER_ROW_DIVISOR,
        0,
        "{}",
        out_constraints.min_bytes_per_row
    );
}

#[cfg_attr(test, test)]
pub(crate) fn cpu_usage_and_no_buffer_memory_constraints_v1() {
    let _serial = serial_test_lock();
    let allocator_1 = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let token_1 = TokenV1::new(token_client_1.into_channel());

    allocator_1.allocate_shared_collection(token_server_1).expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();

    token_1.duplicate(SAME_RIGHTS_U32, token_server_2).expect("token_1 Duplicate");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_1 = CollectionV1::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator_1
        .bind_shared_collection(ClientEnd::new(token_1.into_channel()), collection_server_1)
        .expect("BindSharedCollection 1");

    set_default_collection_name_v1(&collection_1, "");

    // First client has CPU usage constraints but no buffer memory constraints.
    let mut constraints_1 = default_v1_constraints();
    constraints_1.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints_1.min_buffer_count_for_camping = 1;
    constraints_1.has_buffer_memory_constraints = false;

    let mut constraints_2 = default_v1_constraints();
    constraints_2.usage.display = fsysmem::DISPLAY_USAGE_LAYER;
    constraints_2.min_buffer_count_for_camping = 1;
    constraints_2.has_buffer_memory_constraints = true;
    constraints_2.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 1, // must be at least 1 else no participant has specified min size
        max_size_bytes: 0xffff_ffff,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: true,
        cpu_domain_supported: true,
        inaccessible_domain_supported: true,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };

    collection_1.set_constraints(true, &constraints_1).expect("collection_1 SetConstraints");

    let allocator_2 = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1 2");

    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_2 = CollectionV1::new(collection_client_2.into_channel());

    collection_1.sync(INF).expect("collection_1 Sync");

    assert!(!token_client_2.channel().is_invalid());
    allocator_2
        .bind_shared_collection(token_client_2, collection_server_2)
        .expect("BindSharedCollection 2");

    collection_2.set_constraints(true, &constraints_2).expect("collection_2 SetConstraints");

    let (status_1, info_1) =
        collection_1.wait_for_buffers_allocated(INF).expect("collection_1 WaitForBuffersAllocated");
    zx::Status::ok(status_1).expect("collection_1 WaitForBuffersAllocated status");
    assert_eq!(info_1.settings.buffer_settings.coherency_domain, fsysmem::CoherencyDomain::Cpu);
}

#[cfg_attr(test, test)]
pub(crate) fn contiguous_system_ram_is_cached_v1() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    let mut constraints = default_v1_constraints();
    constraints.usage.vulkan = fsysmem::VULKAN_USAGE_TRANSFER_DST;
    constraints.min_buffer_count_for_camping = 1;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 4 * 1024,
        max_size_bytes: 4 * 1024,
        physically_contiguous_required: true,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        // Constraining this to SYSTEM_RAM is redundant for now.
        heap_permitted_count: 1,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };

    collection.set_constraints(true, &constraints).expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let (status, info) =
        collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
    zx::Status::ok(status).expect("WaitForBuffersAllocated status");
    assert_eq!(info.buffer_count, 1);
    assert_eq!(info.settings.buffer_settings.coherency_domain, fsysmem::CoherencyDomain::Cpu);
    assert_eq!(info.settings.buffer_settings.heap, fsysmem::HeapType::SystemRam);
    assert!(info.settings.buffer_settings.is_physically_contiguous);

    // We could potentially map and try some non-aligned accesses, but on x64
    // that'd just work anyway IIRC, so just directly check if the cache policy
    // is cached so that non-aligned accesses will work on aarch64.
    //
    // We're intentionally only requiring this to be true in a test that
    // specifies CoherencyDomain::Cpu - intentionally don't care for
    // CoherencyDomain::Ram or CoherencyDomain::Inaccessible (when not protected).
    // CoherencyDomain::Inaccessible + protected has a separate test.
    let vmo_info =
        info.buffers[0].vmo.as_ref().expect("expected valid VMO").info().expect("vmo info");
    assert_eq!(vmo_info.cache_policy(), zx::CachePolicy::Cached);
}

#[cfg_attr(test, test)]
pub(crate) fn contiguous_system_ram_is_recycled_v1() {
    let _serial = serial_test_lock();
    // This needs to be larger than RAM, to know that this test is really checking if the
    // allocations are being recycled, regardless of what allocation strategy sysmem might be using.
    //
    // Unfortunately, at least under QEMU, allocating zx::system_get_physmem() * 2 takes longer
    // than the test watchdog, so instead of timing out, we early out with println! and fake
    // "success" if that happens.
    //
    // This test currently relies on timeliness/ordering of the `zx::Signals::VMO_ZERO_CHILDREN`
    // signal and notification to sysmem of that signal vs. allocation of more BufferCollection(s), which to
    // some extent could be viewed as an invalid thing to depend on, but on the other hand, if
    // those mechanisms _are_ delayed too much, in practice we might have problems, so ... for now
    // the test is not ashamed to be relying on that.
    let total_bytes_to_allocate = zx::system_get_physmem() * 2;
    let mut total_bytes_allocated: u64 = 0;
    const BYTES_TO_ALLOCATE_PER_PASS: u32 = 2 * 1024 * 1024;
    let deadline_time = zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(10));
    let mut iteration_count: i64 = 0;
    let start_time = zx::MonotonicInstant::get();
    while total_bytes_allocated < total_bytes_to_allocate {
        if zx::MonotonicInstant::get() > deadline_time {
            // Otherwise, we'd potentially trigger the test watchdog. So far we've only seen this
            // happen in QEMU environments.
            println!(
                "\ncontiguous_system_ram_is_recycled_v1() internal timeout - fake success - \
                 total_bytes_allocated so far: {total_bytes_allocated}"
            );
            break;
        }

        let collection =
            make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

        let mut constraints = default_v1_constraints();
        constraints.usage.vulkan = fsysmem::VULKAN_USAGE_TRANSFER_DST;
        constraints.min_buffer_count_for_camping = 1;
        constraints.has_buffer_memory_constraints = true;
        constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
            min_size_bytes: BYTES_TO_ALLOCATE_PER_PASS,
            max_size_bytes: BYTES_TO_ALLOCATE_PER_PASS,
            physically_contiguous_required: true,
            secure_required: false,
            ram_domain_supported: false,
            cpu_domain_supported: true,
            inaccessible_domain_supported: false,
            // Constraining this to SYSTEM_RAM is redundant for now.
            heap_permitted_count: 1,
            heap_permitted: [fsysmem::HeapType::SystemRam; 32],
        };

        collection.set_constraints(true, &constraints).expect("SetConstraints");

        // This is the first round-trip to/from sysmem. A failure here can be due
        // to any step above failing async.
        let (status, info) =
            collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
        zx::Status::ok(status).expect("WaitForBuffersAllocated status");

        assert_eq!(info.buffer_count, 1);
        assert_eq!(info.settings.buffer_settings.coherency_domain, fsysmem::CoherencyDomain::Cpu);
        assert_eq!(info.settings.buffer_settings.heap, fsysmem::HeapType::SystemRam);
        assert!(info.settings.buffer_settings.is_physically_contiguous);

        total_bytes_allocated += u64::from(BYTES_TO_ALLOCATE_PER_PASS);
        iteration_count += 1;

        // Dropping `collection` and `info` should recycle the space used by the VMOs for reuse so
        // that more can be allocated.
    }
    let end_time = zx::MonotonicInstant::get();
    let duration_per_iteration = (end_time - start_time) / iteration_count.max(1);

    println!(
        "duration_per_iteration: {}us, or {}ms",
        duration_per_iteration.into_micros(),
        duration_per_iteration.into_millis()
    );

    if total_bytes_allocated >= total_bytes_to_allocate {
        println!("\ncontiguous_system_ram_is_recycled_v1() real success");
    }
}

#[cfg_attr(test, test)]
pub(crate) fn only_none_usage_fails_v1() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    let mut constraints = default_v1_constraints();
    constraints.usage.none = fsysmem::NONE_USAGE;
    constraints.min_buffer_count_for_camping = 3;
    constraints.min_buffer_count = 5;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 64 * 1024,
        max_size_bytes: 128 * 1024,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };
    debug_assert_eq!(constraints.image_format_constraints_count, 0);
    collection.set_constraints(true, &constraints).expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    //
    // If the aggregate usage only has "none" usage, allocation should fail.
    // Because we weren't waiting at the time that allocation failed, we don't
    // necessarily get a response from the wait.
    match collection.wait_for_buffers_allocated(INF) {
        Err(err) => assert_peer_closed(err),
        Ok((status, _)) => assert_eq!(status, zx::Status::NOT_SUPPORTED.into_raw()),
    }
}

#[cfg_attr(test, test)]
pub(crate) fn none_usage_and_other_usage_from_single_participant_fails_v1() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    const CLIENT_NAME: &str = "TestClient";
    collection.set_debug_client_info(CLIENT_NAME, 6).expect("SetDebugClientInfo");

    let mut constraints = default_v1_constraints();
    // Specify both "none" and "cpu" usage from a single participant, which will
    // cause allocation failure.
    constraints.usage.none = fsysmem::NONE_USAGE;
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN;
    constraints.min_buffer_count_for_camping = 3;
    constraints.min_buffer_count = 5;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 64 * 1024,
        max_size_bytes: 128 * 1024,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };
    debug_assert_eq!(constraints.image_format_constraints_count, 0);
    collection.set_constraints(true, &constraints).expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    //
    // If the aggregate usage has both "none" usage and "cpu" usage from a
    // single participant, allocation should fail.
    match collection.wait_for_buffers_allocated(INF) {
        Err(err) => assert_peer_closed(err),
        Ok((status, _)) => assert_eq!(status, zx::Status::NOT_SUPPORTED.into_raw()),
    }
}

#[cfg_attr(test, test)]
pub(crate) fn none_usage_with_separate_other_usage_succeeds_v1() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let token_1 = TokenV1::new(token_client_1.into_channel());

    // Client 1 creates a token and new LogicalBufferCollection using AllocateSharedCollection().
    allocator.allocate_shared_collection(token_server_1).expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();

    // Client 1 duplicates its token and gives the duplicate to client 2 (this test is single proc,
    // so both clients are coming from this client process - normally the two clients would be in
    // separate processes with token_client_2 transferred to another participant).
    token_1.duplicate(SAME_RIGHTS_U32, token_server_2).expect("token_1 Duplicate");

    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_1 = CollectionV1::new(collection_client_1.into_channel());

    assert!(!token_1.as_channel().is_invalid());
    allocator
        .bind_shared_collection(ClientEnd::new(token_1.into_channel()), collection_server_1)
        .expect("BindSharedCollection 1");

    set_default_collection_name_v1(&collection_1, "");

    let mut constraints_1 = default_v1_constraints();
    constraints_1.usage.none = fsysmem::NONE_USAGE;
    constraints_1.min_buffer_count_for_camping = 3;
    constraints_1.has_buffer_memory_constraints = true;
    constraints_1.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: 64 * 1024,
        max_size_bytes: (512 * 512) * 3 / 2,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };

    // Start with constraints_2 a copy of constraints_1. There are no handles
    // in the constraints struct so a copy is fine here.
    let mut constraints_2 = constraints_1;
    // Modify constraints_2 to set non-"none" usage.
    constraints_2.usage.none = 0;
    constraints_2.usage.vulkan = fsysmem::VULKAN_USAGE_TRANSFER_DST;

    collection_1.set_constraints(true, &constraints_1).expect("collection_1 SetConstraints");

    // Client 2 connects to sysmem separately.
    let allocator_2 = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1 2");

    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_2 = CollectionV1::new(collection_client_2.into_channel());

    // Just because we can, perform this sync as late as possible, just before the
    // BindSharedCollection() via allocator_2. Without this Sync(), the BindSharedCollection()
    // might arrive at the server before the Duplicate() that delivered the server end of
    // token_client_2 to sysmem, which would cause sysmem to not recognize the token.
    collection_1.sync(INF).expect("collection_1 Sync");

    assert!(!token_client_2.channel().is_invalid());
    allocator_2
        .bind_shared_collection(token_client_2, collection_server_2)
        .expect("BindSharedCollection 2");

    collection_2.set_constraints(true, &constraints_2).expect("collection_2 SetConstraints");

    // Only after both participants (both clients) have SetConstraints() will
    // the allocation be successful.
    //
    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let (status_1, _) =
        collection_1.wait_for_buffers_allocated(INF).expect("collection_1 WaitForBuffersAllocated");

    // Success when at least one participant specifies "none" usage and at least
    // one participant specifies a usage other than "none".
    zx::Status::ok(status_1).expect("collection_1 WaitForBuffersAllocated status");
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_bgr24_v1() {
    let _serial = serial_test_lock();
    const WIDTH: u32 = 600;
    const HEIGHT: u32 = 1;
    const BYTES_PER_PIXEL_BGR24: u32 = 3;
    const STRIDE: u32 = WIDTH * BYTES_PER_PIXEL_BGR24;
    const DIVISOR: u32 = 32;
    const STRIDE_ALIGN: u32 = (STRIDE + DIVISOR - 1) & !(DIVISOR - 1);

    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints.min_buffer_count_for_camping = 3;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: STRIDE,
        max_size_bytes: STRIDE_ALIGN,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: true,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 1,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };
    constraints.image_format_constraints_count = 1;
    let image_constraints = &mut constraints.image_format_constraints[0];
    image_constraints.pixel_format.type_ = fsysmem::PixelFormatType::Bgr24;
    image_constraints.color_spaces_count = 1;
    image_constraints.color_space[0] = fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Srgb };
    // The min dimensions intentionally imply a min size that's larger than
    // buffer_memory_constraints.min_size_bytes.
    image_constraints.min_coded_width = WIDTH;
    image_constraints.max_coded_width = u32::MAX;
    image_constraints.min_coded_height = HEIGHT;
    image_constraints.max_coded_height = u32::MAX;
    image_constraints.min_bytes_per_row = STRIDE;
    image_constraints.max_bytes_per_row = u32::MAX;
    image_constraints.max_coded_width_times_coded_height = u32::MAX;
    image_constraints.layers = 1;
    image_constraints.coded_width_divisor = 1;
    image_constraints.coded_height_divisor = 1;
    image_constraints.bytes_per_row_divisor = DIVISOR;
    image_constraints.start_offset_divisor = DIVISOR;
    image_constraints.display_width_divisor = 1;
    image_constraints.display_height_divisor = 1;

    collection.set_constraints(true, &constraints).expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let (status, buffer_collection_info) =
        collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
    zx::Status::ok(status).expect("WaitForBuffersAllocated status");

    assert_eq!(buffer_collection_info.buffer_count, 3);
    assert_eq!(buffer_collection_info.settings.buffer_settings.size_bytes, STRIDE_ALIGN);
    assert!(!buffer_collection_info.settings.buffer_settings.is_physically_contiguous);
    assert!(!buffer_collection_info.settings.buffer_settings.is_secure);
    assert_eq!(
        buffer_collection_info.settings.buffer_settings.coherency_domain,
        fsysmem::CoherencyDomain::Cpu
    );
    // We specified image_format_constraints so the result must also have
    // image_format_constraints.
    assert!(buffer_collection_info.settings.has_image_format_constraints);
    assert_eq!(
        buffer_collection_info.settings.image_format_constraints.pixel_format.type_,
        fsysmem::PixelFormatType::Bgr24
    );

    for (i, buffer) in buffer_collection_info.buffers.iter().enumerate() {
        if i < 3 {
            let vmo = buffer.vmo.as_ref().expect("expected valid VMO");
            let size_bytes = vmo.get_size().expect("vmo get_size");
            // The portion of the VMO the client can use is large enough to hold the min image size,
            // despite the min buffer size being smaller.
            assert!(buffer_collection_info.settings.buffer_settings.size_bytes >= STRIDE_ALIGN);
            // The vmo has room for the nominal size of the portion of the VMO the client can use.
            assert!(
                buffer.vmo_usable_start
                    + u64::from(buffer_collection_info.settings.buffer_settings.size_bytes)
                    <= size_bytes
            );
        } else {
            assert!(buffer.vmo.is_none());
        }
    }

    collection.close().expect("collection Close");
}

// Test that closing a token handle that's had Close() called on it doesn't crash sysmem.
#[cfg_attr(test, test)]
pub(crate) fn close_token_v1() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let token_1 = TokenV1::new(token_client_1.into_channel());

    allocator.allocate_shared_collection(token_server_1).expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let token_2 = TokenV1::new(token_client_2.into_channel());

    token_1.duplicate(SAME_RIGHTS_U32, token_server_2).expect("token_1 Duplicate");

    token_1.sync(INF).expect("token_1 Sync");
    token_1.close().expect("token_1 Close");
    drop(token_1);

    // Try to ensure sysmem processes the token closure before the sync.
    nanosleep_duration(zx::MonotonicDuration::from_millis(5));

    token_2.sync(INF).expect("token_2 Sync");
}

#[cfg(not(test))]
pub(crate) const BOOTFS_TESTS: &[sysmem_test_common::BootfsTest] = sysmem_test_common::bootfs_tests![
    service_connection_v1,
    verify_buffer_collection_token_v1,
    token_one_participant_no_image_constraints_v1,
    token_one_participant_colorspace_ranking_v1,
    attach_lifetime_tracking_v1,
    token_one_participant_with_image_constraints_v1,
    min_buffer_count_v1,
    buffer_name_v1,
    no_token_v1,
    no_sync_v1,
    multiple_participants_v1,
    complicated_format_modifiers_v1,
    multiple_participants_colorspace_ranking_v1,
    multiple_participants_two_image_format_constraints_same_pixel_format_compatible_colorspaces_v1,
    duplicate_sync_v1,
    close_with_outstanding_wait_v1,
    constraints_retained_beyond_clean_close_v1,
    heap_constraints_v1,
    cpu_usage_and_inaccessible_domain_fails_v1,
    system_ram_heap_supports_all_domains_v1,
    required_size_v1,
    bytes_per_row_min_row_v1,
    cpu_usage_and_no_buffer_memory_constraints_v1,
    contiguous_system_ram_is_cached_v1,
    contiguous_system_ram_is_recycled_v1,
    only_none_usage_fails_v1,
    none_usage_and_other_usage_from_single_participant_fails_v1,
    none_usage_with_separate_other_usage_succeeds_v1,
    pixel_format_bgr24_v1,
    close_token_v1,
];
