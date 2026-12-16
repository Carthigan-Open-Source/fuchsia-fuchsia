// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared FIDL V1 test helpers for `sysmem-test-v1`.

use fidl::endpoints::{ClientEnd, create_endpoints};
use fidl_fuchsia_sysmem as fsysmem;
use fuchsia_component::client::connect_to_protocol_sync;
use sysmem_test_common::{AttachTiming, current_test_name, nanosleep_duration};

pub type AllocatorV1 = fsysmem::AllocatorSynchronousProxy;
pub type TokenV1 = fsysmem::BufferCollectionTokenSynchronousProxy;
pub type CollectionV1 = fsysmem::BufferCollectionSynchronousProxy;
pub type GroupV1 = fsysmem::BufferCollectionTokenGroupSynchronousProxy;

pub const INF: zx::MonotonicInstant = zx::MonotonicInstant::INFINITE;
pub const SAME_RIGHTS_U32: u32 = zx::Rights::SAME_RIGHTS.bits();

pub use sysmem_version::{
    default_v1_buffer_collection_constraints as default_v1_constraints,
    default_v1_buffer_memory_constraints,
};

/// Returns a `BufferCollectionConstraints` populated with the FIDL struct default values from
/// `fuchsia.sysmem/constraints.fidl` (notably `cpu_domain_supported = true`,
/// `max_size_bytes = u32::MAX`, `layers = 1`, and divisor fields `= 1`).
pub fn natural_default_v1_constraints() -> fsysmem::BufferCollectionConstraints {
    let mut bmc = default_v1_buffer_memory_constraints();
    bmc.max_size_bytes = u32::MAX;
    bmc.cpu_domain_supported = true;

    let mut ifc = sysmem_version::default_v1_image_format_constraints();
    ifc.max_coded_width_times_coded_height = u32::MAX;
    ifc.layers = 1;
    ifc.coded_width_divisor = 1;
    ifc.coded_height_divisor = 1;
    ifc.bytes_per_row_divisor = 1;
    ifc.start_offset_divisor = 1;
    ifc.display_width_divisor = 1;
    ifc.display_height_divisor = 1;

    fsysmem::BufferCollectionConstraints {
        buffer_memory_constraints: bmc,
        image_format_constraints: [ifc; 32],
        ..default_v1_constraints()
    }
}

pub fn connect_to_sysmem_service_v1() -> Result<AllocatorV1, zx::Status> {
    let allocator =
        connect_to_protocol_sync::<fsysmem::AllocatorMarker>().map_err(|_| zx::Status::INTERNAL)?;
    allocator
        .set_debug_client_info(&current_test_name(), 0)
        .expect("AllocatorV1.SetDebugClientInfo");
    Ok(allocator)
}

pub fn verify_connectivity_v1(allocator: &AllocatorV1) -> Result<(), fidl::Error> {
    let (collection_client_end, collection_server_end) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    allocator.allocate_non_shared_collection(collection_server_end)?;
    let collection = CollectionV1::new(collection_client_end.into_channel());
    collection.sync(INF)?;
    Ok(())
}

pub fn set_default_collection_name_v1(collection: &CollectionV1, suffix: &str) {
    const PRIORITY: u32 = 1_000_000;
    let name = if suffix.is_empty() {
        "sysmem-test-v1".to_string()
    } else {
        format!("sysmem-test-v1-{suffix}")
    };
    collection.set_name(PRIORITY, &name).expect("BufferCollectionV1.SetName");
}

pub fn make_single_participant_collection_v1() -> Result<CollectionV1, zx::Status> {
    // We could use AllocateNonSharedCollection() to implement this function, but we're already
    // using AllocateNonSharedCollection() during verify_connectivity_v1(), so instead just set up
    // the more general (and more real) way here.
    let allocator = connect_to_sysmem_service_v1()?;
    let (token_client_end, token_server_end) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    allocator.allocate_shared_collection(token_server_end).expect("AllocateSharedCollection");

    let (collection_client_end, collection_server_end) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    assert!(!token_client_end.channel().is_invalid());
    allocator
        .bind_shared_collection(token_client_end, collection_server_end)
        .expect("BindSharedCollection");

    let collection = CollectionV1::new(collection_client_end.into_channel());
    set_default_collection_name_v1(&collection, "");
    Ok(collection)
}

pub fn create_initial_token_v1() -> TokenV1 {
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");
    let (token_client, token_server) = create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    allocator.allocate_shared_collection(token_server).expect("AllocateSharedCollection");
    let token = TokenV1::new(token_client.into_channel());
    token.sync(INF).expect("initial token Sync");
    token
}

pub fn create_clients_v1(client_count: u32) -> Vec<CollectionV1> {
    let mut result = Vec::with_capacity(client_count as usize);
    let mut next_token = Some(create_initial_token_v1());
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");
    for i in 0..client_count {
        let cur_token = next_token.take().unwrap();
        if i < client_count - 1 {
            let (token_client, token_server) =
                create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
            cur_token.duplicate(SAME_RIGHTS_U32, token_server).expect("token Duplicate");
            next_token = Some(TokenV1::new(token_client.into_channel()));
        }
        let (collection_client, collection_server) =
            create_endpoints::<fsysmem::BufferCollectionMarker>();
        allocator
            .bind_shared_collection(ClientEnd::new(cur_token.into_channel()), collection_server)
            .expect("BindSharedCollection");
        let collection = CollectionV1::new(collection_client.into_channel());
        set_default_collection_name_v1(&collection, &format!("{i}"));
        if i < client_count - 1 {
            // Ensure next_token is usable.
            collection.sync(INF).expect("collection Sync");
        }
        result.push(collection);
    }
    result
}

pub fn create_token_under_token_v1(token_a: &TokenV1) -> TokenV1 {
    let (token_b_client, token_b_server) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    token_a.duplicate(SAME_RIGHTS_U32, token_b_server).expect("token Duplicate");
    let token_b = TokenV1::new(token_b_client.into_channel());
    token_b.sync(INF).expect("token_b Sync");
    token_b
}

pub fn create_group_under_token_v1(token: &TokenV1) -> GroupV1 {
    let (group_client, group_server) =
        create_endpoints::<fsysmem::BufferCollectionTokenGroupMarker>();
    token
        .create_buffer_collection_token_group(group_server)
        .expect("CreateBufferCollectionTokenGroup");
    let group = GroupV1::new(group_client.into_channel());
    group.sync(INF).expect("group Sync");
    group
}

pub fn create_token_under_group_v1(group: &GroupV1, rights_attenuation_mask: u32) -> TokenV1 {
    let (token_client, token_server) = create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let mut req = fsysmem::BufferCollectionTokenGroupCreateChildRequest {
        token_request: Some(token_server),
        ..Default::default()
    };
    if rights_attenuation_mask != SAME_RIGHTS_U32 {
        req.rights_attenuation_mask = Some(rights_attenuation_mask);
    }
    group.create_child(req).expect("group CreateChild");
    let token = TokenV1::new(token_client.into_channel());
    token.sync(INF).expect("child token Sync");
    token
}

pub fn check_token_alive_v1(token: &TokenV1) {
    const ITERATIONS: u32 = 1;
    for _ in 0..ITERATIONS {
        nanosleep_duration(zx::MonotonicDuration::from_micros(500));
        token.sync(INF).expect("token should still be alive");
    }
}

pub fn check_group_alive_v1(group: &GroupV1) {
    const ITERATIONS: u32 = 1;
    for _ in 0..ITERATIONS {
        nanosleep_duration(zx::MonotonicDuration::from_micros(500));
        group.sync(INF).expect("group should still be alive");
    }
}

pub fn convert_token_to_collection_v1(token: TokenV1) -> CollectionV1 {
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");
    let (collection_client, collection_server) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    allocator
        .bind_shared_collection(ClientEnd::new(token.into_channel()), collection_server)
        .expect("BindSharedCollection");
    CollectionV1::new(collection_client.into_channel())
}

pub fn set_picky_constraints_v1(collection: &CollectionV1, exact_buffer_size: u32) {
    assert_eq!(exact_buffer_size % zx::system_get_page_size(), 0);
    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints.min_buffer_count_for_camping = 1;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: exact_buffer_size,
        max_size_bytes: exact_buffer_size,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };
    collection.set_constraints(true, &constraints).expect("SetConstraints");
}

pub fn set_min_camping_constraints_v1(
    collection: &CollectionV1,
    min_buffer_count_for_camping: u32,
    max_buffer_count: u32,
) {
    let page_size = zx::system_get_page_size();
    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints.min_buffer_count_for_camping = min_buffer_count_for_camping;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: page_size,
        max_size_bytes: page_size,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: false,
        heap_permitted_count: 0,
        heap_permitted: [fsysmem::HeapType::SystemRam; 32],
    };
    if max_buffer_count != 0 {
        constraints.max_buffer_count = max_buffer_count;
    }
    collection.set_constraints(true, &constraints).expect("SetConstraints");
}

pub fn attach_token_succeeds_v1(
    attach_timing: AttachTiming,
    mut modify_constraints_initiator: impl FnMut(&mut fsysmem::BufferCollectionConstraints),
    mut modify_constraints_participant: impl FnMut(&mut fsysmem::BufferCollectionConstraints),
    mut modify_constraints_attached: impl FnMut(&mut fsysmem::BufferCollectionConstraints),
    mut verify_info: impl FnMut(&mut fsysmem::BufferCollectionInfo2),
    expected_buffer_count: u32,
) -> bool {
    let attach_before_also = !matches!(attach_timing, AttachTiming::AfterAllocation);
    let fail_attached_early = matches!(attach_timing, AttachTiming::BeforeAllocationFailEarly);
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    // Client 1 creates a token and new LogicalBufferCollection using AllocateSharedCollection().
    allocator.allocate_shared_collection(token_server_1).expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    // Client 1 duplicates its token and gives the duplicate to client 2 (this test is single proc,
    // so both clients are coming from this client process - normally the two clients would be in
    // separate processes with token_client_2 transferred to another participant).
    let token_1 = TokenV1::new(token_client_1.into_channel());
    token_1.duplicate(SAME_RIGHTS_U32, token_server_2).expect("token_1 Duplicate");

    // Client 3 is attached later.
    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_1 = CollectionV1::new(collection_client_1.into_channel());

    let token_1_client_end = ClientEnd::new(token_1.into_channel());
    assert!(!token_1_client_end.channel().is_invalid());
    allocator
        .bind_shared_collection(token_1_client_end, collection_server_1)
        .expect("BindSharedCollection 1");

    let mut constraints_1 = default_v1_constraints();
    constraints_1.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints_1.min_buffer_count_for_camping = 3;
    constraints_1.has_buffer_memory_constraints = true;
    constraints_1.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        // This min_size_bytes is intentionally too small to hold the min_coded_width and
        // min_coded_height in NV12 format.
        min_size_bytes: 64 * 1024,
        // Allow a max that's just large enough to accommodate the size implied by the min frame
        // size and PixelFormat.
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
    let ic1 = &mut constraints_1.image_format_constraints[0];
    ic1.pixel_format.type_ = fsysmem::PixelFormatType::Nv12;
    ic1.color_spaces_count = 1;
    ic1.color_space[0] = fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec709 };
    // The min dimensions intentionally imply a min size that's larger than
    // buffer_memory_constraints.min_size_bytes.
    ic1.min_coded_width = 256;
    ic1.max_coded_width = u32::MAX;
    ic1.min_coded_height = 256;
    ic1.max_coded_height = u32::MAX;
    ic1.min_bytes_per_row = 256;
    ic1.max_bytes_per_row = u32::MAX;
    ic1.max_coded_width_times_coded_height = u32::MAX;
    ic1.layers = 1;
    ic1.coded_width_divisor = 2;
    ic1.coded_height_divisor = 2;
    ic1.bytes_per_row_divisor = 2;
    ic1.start_offset_divisor = 2;
    ic1.display_width_divisor = 1;
    ic1.display_height_divisor = 1;

    let mut constraints_2 = constraints_1;
    // Modify constraints_2 to require double the width and height.
    constraints_2.image_format_constraints[0].min_coded_width = 512;
    constraints_2.image_format_constraints[0].min_coded_height = 512;

    modify_constraints_initiator(&mut constraints_1);
    collection_1.set_constraints(true, &constraints_1).expect("collection_1 SetConstraints");

    // Client 2 connects to sysmem separately.
    let allocator_2 = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1 2");
    let (collection_client_2, collection_server_2) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let collection_2 = CollectionV1::new(collection_client_2.into_channel());

    // Just because we can, perform this sync as late as possible, just before the
    // BindSharedCollection() via allocator_2. Without this Sync(), the BindSharedCollection() might
    // arrive at the server before the Duplicate() that delivered the server end of token_client_2
    // to sysmem, which would cause sysmem to not recognize the token.
    collection_1.sync(INF).expect("collection_1 Sync");

    assert!(!token_client_2.channel().is_invalid());
    allocator_2
        .bind_shared_collection(token_client_2, collection_server_2)
        .expect("BindSharedCollection 2");

    // Not all constraints have been input, so the buffers haven't been allocated yet.
    assert_eq!(
        collection_1.check_buffers_allocated(INF).expect("check_1"),
        zx::Status::UNAVAILABLE.into_raw()
    );
    assert_eq!(
        collection_2.check_buffers_allocated(INF).expect("check_2"),
        zx::Status::UNAVAILABLE.into_raw()
    );

    let mut token_client_3: Option<ClientEnd<fsysmem::BufferCollectionTokenMarker>> = None;

    let use_collection_2_to_attach_token_3 =
        |token_client_3: &mut Option<ClientEnd<fsysmem::BufferCollectionTokenMarker>>| {
            *token_client_3 = None;
            let (client, server) = create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
            collection_2.attach_token(SAME_RIGHTS_U32, server).expect("collection_2 AttachToken");
            // Since we're not doing any Duplicate()s first or anything like that (which could allow
            // us to share the round trip), go ahead and Sync() the token creation to sysmem now.
            collection_2.sync(INF).expect("collection_2 Sync");
            *token_client_3 = Some(client);
        };

    if attach_before_also {
        use_collection_2_to_attach_token_3(&mut token_client_3);
    }

    // The AttachToken() participant needs to set constraints also, but it will never hold up
    // initial allocation.
    let mut constraints_3 = default_v1_constraints();
    constraints_3.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints_3.has_buffer_memory_constraints = true;
    constraints_3.buffer_memory_constraints.cpu_domain_supported = true;
    modify_constraints_attached(&mut constraints_3);

    let mut collection_3: Option<CollectionV1> = None;

    let collection_client_3_set_constraints =
        |token_client_3: &mut Option<ClientEnd<fsysmem::BufferCollectionTokenMarker>>,
         collection_3: &mut Option<CollectionV1>| {
            if let Some(old_c3) = collection_3.take() {
                // TODO(https://fxbug.dev/360987653): Instead of the code in this block, switch to
                // the mechanism provided by the fix to https://fxbug.dev/360987653 which will
                // provide a nicer way to achieve this.
                //
                // As a workaround for now until https://fxbug.dev/360987653 is fixed, we can detect
                // when the server has fully finished cleaning up collection_3 by attaching a child
                // token, closing collection_3 client side, and noticing when the child token sees
                // PEER_CLOSED.
                //
                // This way we avoid the old collection_3 still having "dibs" on any buffers, which
                // would otherwise potentially cause the new logical allocation to fail.
                //
                // It wouldn't work to intentionally trigger failure using an intentionally broken
                // request via collection_3 and notice when collection_3 sees PEER_CLOSED, because
                // the channel server end can close before the server finishes its teardown path
                // when close is initiated server-side during FIDL request handling.
                //
                // In contrast, the fix for https://fxbug.dev/360987653 will provide a way to know
                // when the server has fully cleaned up its context for collection_3 without relying
                // on any server impl details or caring about FIDL server binding implementation
                // details.
                let (tmp_attached_client, tmp_attached_server) =
                    create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
                old_c3
                    .attach_token(SAME_RIGHTS_U32, tmp_attached_server)
                    .expect("old collection_3 AttachToken");
                // This will async trigger the server to clean up both collection_3 and tmp_attached
                // without returning to its executor in between. Detecting via tmp_attached_client
                // works but relies on this server impl detail (see TODO above).
                drop(old_c3);
                tmp_attached_client
                    .channel()
                    .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, INF)
                    .to_result()
                    .expect("wait for tmp_attached PEER_CLOSED");
                // Now we know that the old collection_3 has been fully torn down server-side.
            }
            debug_assert!(collection_3.is_none());

            let (c3_client, c3_server) = create_endpoints::<fsysmem::BufferCollectionMarker>();
            let c3 = CollectionV1::new(c3_client.into_channel());
            let tok3 = token_client_3.take().expect("token_client_3 must be set");
            allocator_2.bind_shared_collection(tok3, c3_server).expect("BindSharedCollection 3");
            c3.set_constraints(true, &constraints_3).expect("collection_3 SetConstraints");
            *collection_3 = Some(c3);
        };

    if attach_before_also {
        collection_client_3_set_constraints(&mut token_client_3, &mut collection_3);
        if fail_attached_early {
            // Also close the channel to simulate early client 3 failure before allocation.
            collection_3 = None;
        }
    }

    // Only after all non-AttachToken() participants have SetConstraints() will the initial
    // allocation be successful. The initial allocation will always succeed regardless of how
    // uncooperative the AttachToken() client 3 is being with its constraints.
    modify_constraints_participant(&mut constraints_2);
    collection_2.set_constraints(true, &constraints_2).expect("collection_2 SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due to any step above
    // failing async.
    let (status_1, mut buffer_collection_info_1) =
        collection_1.wait_for_buffers_allocated(INF).expect("collection_1 WaitForBuffersAllocated");
    zx::Status::ok(status_1).expect("collection_1 WaitForBuffersAllocated status");

    zx::Status::ok(collection_1.check_buffers_allocated(INF).expect("check_good_1"))
        .expect("check_good_1 status");
    zx::Status::ok(collection_2.check_buffers_allocated(INF).expect("check_good_2"))
        .expect("check_good_2 status");

    let (status_2, mut buffer_collection_info_2) =
        collection_2.wait_for_buffers_allocated(INF).expect("collection_2 WaitForBuffersAllocated");
    zx::Status::ok(status_2).expect("collection_2 WaitForBuffersAllocated status");

    // buffer_collection_info_1 and buffer_collection_info_2 should be exactly equal except their
    // non-zero handle values, which should be different. We verify the handle values then check
    // that the structs are exactly the same with handle values cleared out.
    for i in 0..buffer_collection_info_1.buffers.len() {
        assert_eq!(
            buffer_collection_info_1.buffers[i].vmo.is_some(),
            buffer_collection_info_2.buffers[i].vmo.is_some()
        );
        if let (Some(v1), Some(v2)) =
            (&buffer_collection_info_1.buffers[i].vmo, &buffer_collection_info_2.buffers[i].vmo)
        {
            // The handle values must be different.
            assert_ne!(v1.raw_handle(), v2.raw_handle());
            // For now, the koid(s) are expected to be equal. This is not a fundamental check, in
            // that sysmem could legitimately change in future to vend separate child VMOs (of the
            // same portion of a non-copy-on-write parent VMO) to the two participants and that
            // would still be potentially valid overall.
            assert_eq!(v1.koid().expect("v1 koid"), v2.koid().expect("v2 koid"));
        }
    }

    // Verify that buffer_collection_info_1 paid attention to constraints_2, and that
    // buffer_collection_info_2 makes sense. This also indirectly confirms that
    // buffer_collection_info_3 paid attention to constraints_2.
    assert_eq!(buffer_collection_info_1.buffer_count, expected_buffer_count);
    // The size should be sufficient for the whole NV12 frame, not just min_size_bytes. In other
    // words, the portion of the VMO the client can use is large enough to hold the min image size,
    // despite the min buffer size being smaller.
    assert!(buffer_collection_info_1.settings.buffer_settings.size_bytes >= (512 * 512) * 3 / 2);
    assert!(!buffer_collection_info_1.settings.buffer_settings.is_physically_contiguous);
    assert!(!buffer_collection_info_1.settings.buffer_settings.is_secure);
    // We specified image_format_constraints so the result must also have
    // image_format_constraints.
    assert!(buffer_collection_info_1.settings.has_image_format_constraints);

    for i in 0..64usize {
        if i < expected_buffer_count as usize {
            let v1 = buffer_collection_info_1.buffers[i].vmo.as_ref().unwrap();
            let v2 = buffer_collection_info_2.buffers[i].vmo.as_ref().unwrap();
            let size_bytes_1 = v1.get_size().expect("v1 get_size");
            let size_bytes_2 = v2.get_size().expect("v2 get_size");
            // The VMO has room for the nominal size of the portion of the VMO the client can use.
            // These checks should pass even if sysmem were to vend different child VMOs to the two
            // participants.
            assert!(
                buffer_collection_info_1.buffers[i].vmo_usable_start
                    + buffer_collection_info_1.settings.buffer_settings.size_bytes as u64
                    <= size_bytes_1
            );
            assert!(
                buffer_collection_info_2.buffers[i].vmo_usable_start
                    + buffer_collection_info_2.settings.buffer_settings.size_bytes as u64
                    <= size_bytes_2
            );
        } else {
            assert!(buffer_collection_info_1.buffers[i].vmo.is_none());
            assert!(buffer_collection_info_2.buffers[i].vmo.is_none());
        }
    }

    if attach_before_also && collection_3.is_none() {
        // We already failed collection_3 early, so AttachToken() can't succeed, but we've checked
        // that initial allocation did succeed despite the pre-allocation failure of client 3.
        return false;
    }

    if attach_before_also {
        match collection_3.as_ref().unwrap().wait_for_buffers_allocated(INF) {
            Ok((status, _)) if status == zx::sys::ZX_OK => {}
            _ => return false,
        }
    }

    let mut buffer_collection_info_3 = sysmem_version::default_v1_buffer_collection_info();
    const ITERATION_COUNT: u32 = 3;
    for i in 0..ITERATION_COUNT {
        if i != 0 || !attach_before_also {
            use_collection_2_to_attach_token_3(&mut token_client_3);
            collection_client_3_set_constraints(&mut token_client_3, &mut collection_3);
        }

        // The collection_client_3_set_constraints() above closed the old collection_3, which the
        // sysmem server treats as a client 3 failure, but because client 3 was created via
        // AttachToken(), the failure of client 3 doesn't cause failure of the
        // LogicalBufferCollection.
        //
        // Give some time to fail if it were going to (but it shouldn't).
        nanosleep_duration(zx::MonotonicDuration::from_millis(250));
        collection_1.sync(INF).expect("LogicalBufferCollection still ok");

        let info_3 = match collection_3.as_ref().unwrap().wait_for_buffers_allocated(INF) {
            Ok((status, info)) if status == zx::sys::ZX_OK => info,
            _ => return false,
        };
        buffer_collection_info_3 = info_3;

        for idx in 0..buffer_collection_info_1.buffers.len() {
            assert_eq!(
                buffer_collection_info_1.buffers[idx].vmo.is_some(),
                buffer_collection_info_3.buffers[idx].vmo.is_some()
            );
            if let (Some(v1), Some(v2), Some(v3)) = (
                &buffer_collection_info_1.buffers[idx].vmo,
                &buffer_collection_info_2.buffers[idx].vmo,
                &buffer_collection_info_3.buffers[idx].vmo,
            ) {
                // The handle values must be different.
                assert_ne!(v1.raw_handle(), v3.raw_handle());
                assert_ne!(v2.raw_handle(), v3.raw_handle());
                // For now, the koid(s) are expected to be equal. This is not a fundamental check,
                // in that sysmem could legitimately change in future to vend separate child VMOs
                // (of the same portion of a non-copy-on-write parent VMO) to the two participants
                // and that would still be potentially valid overall.
                assert_eq!(v1.koid().expect("v1 koid"), v3.koid().expect("v3 koid"));
            }
        }
    }

    verify_info(&mut buffer_collection_info_1);

    // Clear out vmo handles and compare all three collections.
    for i in 0..buffer_collection_info_1.buffers.len() {
        buffer_collection_info_1.buffers[i].vmo = None;
        buffer_collection_info_2.buffers[i].vmo = None;
        buffer_collection_info_3.buffers[i].vmo = None;
    }

    assert_eq!(buffer_collection_info_1, buffer_collection_info_2);
    assert_eq!(buffer_collection_info_1, buffer_collection_info_3);

    true
}
