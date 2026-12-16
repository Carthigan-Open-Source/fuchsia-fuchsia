// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared FIDL V2 test helpers for `sysmem-test-v2`.

use fidl::endpoints::{ClientEnd, create_endpoints};
use fidl_fuchsia_images2 as fimages2;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fidl_fuchsia_sysmem2_internal as fsysmem2_internal;
use fuchsia_component::client::connect_to_protocol_sync;
use sysmem_test_common::{AttachTiming, current_test_name, nanosleep_duration};

pub type AllocatorV2 = fsysmem2::AllocatorSynchronousProxy;
pub type TokenV2 = fsysmem2::BufferCollectionTokenSynchronousProxy;
pub type CollectionV2 = fsysmem2::BufferCollectionSynchronousProxy;
pub type GroupV2 = fsysmem2::BufferCollectionTokenGroupSynchronousProxy;

pub const INF: zx::MonotonicInstant = zx::MonotonicInstant::INFINITE;

/// Connects to `fuchsia.sysmem2.Allocator` and sets debug client info using the current test name.
pub fn connect_to_sysmem_service_v2() -> Result<AllocatorV2, zx::Status> {
    let allocator = connect_to_protocol_sync::<fsysmem2::AllocatorMarker>()
        .map_err(|_| zx::Status::INTERNAL)?;
    allocator
        .set_debug_client_info(&fsysmem2::AllocatorSetDebugClientInfoRequest {
            name: Some(current_test_name()),
            id: Some(0),
            ..Default::default()
        })
        .expect("Allocator.SetDebugClientInfo");
    Ok(allocator)
}

/// Verifies basic connectivity to a `fuchsia.sysmem2.Allocator` via `AllocateNonSharedCollection`
/// + `Sync`.
pub fn verify_connectivity_v2(allocator: &AllocatorV2) -> Result<(), fidl::Error> {
    let (collection_client_end, collection_server_end) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    allocator.allocate_non_shared_collection(
        fsysmem2::AllocatorAllocateNonSharedCollectionRequest {
            collection_request: Some(collection_server_end),
            ..Default::default()
        },
    )?;
    let collection = CollectionV2::new(collection_client_end.into_channel());
    collection.sync(INF)?;
    Ok(())
}

pub fn set_default_collection_name_v2(collection: &CollectionV2, suffix: &str) {
    const PRIORITY: u32 = 1_000_000;
    let name = if suffix.is_empty() {
        "sysmem-test-v2".to_string()
    } else {
        format!("sysmem-test-v2-{suffix}")
    };
    collection
        .set_name(&fsysmem2::NodeSetNameRequest {
            name: Some(name),
            priority: Some(PRIORITY),
            ..Default::default()
        })
        .expect("BufferCollection.SetName");
}

pub fn make_single_participant_collection_v2() -> Result<CollectionV2, zx::Status> {
    // We could use AllocateNonSharedCollection() to implement this function, but we're already
    // using AllocateNonSharedCollection() during verify_connectivity_v2(), so instead just set up
    // the more general (and more real) way here.
    let allocator = connect_to_sysmem_service_v2()?;
    let (token_client_end, token_server_end) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    allocator
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server_end),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");

    let (collection_client_end, collection_server_end) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    assert!(!token_client_end.channel().is_invalid());
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(token_client_end),
            buffer_collection_request: Some(collection_server_end),
            ..Default::default()
        })
        .expect("BindSharedCollection");

    let collection = CollectionV2::new(collection_client_end.into_channel());
    set_default_collection_name_v2(&collection, "");
    Ok(collection)
}

pub fn create_initial_token_v2() -> TokenV2 {
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");
    let (token_client, token_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    allocator
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");
    let token = TokenV2::new(token_client.into_channel());
    token.sync(INF).expect("initial token Sync");
    token
}

pub fn create_clients_v2(client_count: u32) -> Vec<CollectionV2> {
    let mut result = Vec::with_capacity(client_count as usize);
    let mut next_token = Some(create_initial_token_v2());
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");
    for i in 0..client_count {
        let cur_token = next_token.take().unwrap();
        if i < client_count - 1 {
            let (token_client, token_server) =
                create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
            cur_token
                .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                    rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                    token_request: Some(token_server),
                    ..Default::default()
                })
                .expect("token Duplicate");
            next_token = Some(TokenV2::new(token_client.into_channel()));
        }
        let (collection_client, collection_server) =
            create_endpoints::<fsysmem2::BufferCollectionMarker>();
        allocator
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(ClientEnd::new(cur_token.into_channel())),
                buffer_collection_request: Some(collection_server),
                ..Default::default()
            })
            .expect("BindSharedCollection");
        let collection = CollectionV2::new(collection_client.into_channel());
        set_default_collection_name_v2(&collection, &format!("{i}"));
        if i < client_count - 1 {
            // Ensure next_token is usable.
            collection.sync(INF).expect("collection Sync");
        }
        result.push(collection);
    }
    result
}

pub fn create_token_under_token_v2(token_a: &TokenV2) -> TokenV2 {
    let (token_b_client, token_b_server) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    token_a
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(token_b_server),
            ..Default::default()
        })
        .expect("token Duplicate");
    let token_b = TokenV2::new(token_b_client.into_channel());
    token_b.sync(INF).expect("token_b Sync");
    token_b
}

pub fn create_group_under_token_v2(token: &TokenV2) -> GroupV2 {
    let (group_client, group_server) =
        create_endpoints::<fsysmem2::BufferCollectionTokenGroupMarker>();
    token
        .create_buffer_collection_token_group(
            fsysmem2::BufferCollectionTokenCreateBufferCollectionTokenGroupRequest {
                group_request: Some(group_server),
                ..Default::default()
            },
        )
        .expect("CreateBufferCollectionTokenGroup");
    let group = GroupV2::new(group_client.into_channel());
    group.sync(INF).expect("group Sync");
    group
}

pub fn create_token_under_group_v2(
    group: &GroupV2,
    rights_attenuation_mask: zx::Rights,
) -> TokenV2 {
    let (token_client, token_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    let mut req = fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
        token_request: Some(token_server),
        ..Default::default()
    };
    if rights_attenuation_mask != zx::Rights::SAME_RIGHTS {
        req.rights_attenuation_mask = Some(rights_attenuation_mask);
    }
    group.create_child(req).expect("group CreateChild");
    let token = TokenV2::new(token_client.into_channel());
    token.sync(INF).expect("child token Sync");
    token
}

pub fn check_token_alive_v2(token: &TokenV2) {
    const ITERATIONS: u32 = 1;
    for _ in 0..ITERATIONS {
        nanosleep_duration(zx::MonotonicDuration::from_micros(500));
        token.sync(INF).expect("token should still be alive");
    }
}

pub fn check_group_alive_v2(group: &GroupV2) {
    const ITERATIONS: u32 = 1;
    for _ in 0..ITERATIONS {
        nanosleep_duration(zx::MonotonicDuration::from_micros(500));
        group.sync(INF).expect("group should still be alive");
    }
}

pub fn convert_token_to_collection_v2(token: TokenV2) -> CollectionV2 {
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");
    let (collection_client, collection_server) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(ClientEnd::new(token.into_channel())),
            buffer_collection_request: Some(collection_server),
            ..Default::default()
        })
        .expect("BindSharedCollection");
    CollectionV2::new(collection_client.into_channel())
}

/// Sends `AttachToken` with a raw `u32` `rights_attenuation_mask` (such as `u32::MAX`) over an
/// existing `CollectionV2` channel using the wire-identical `ServerBufferCollectionV2` protocol.
///
/// Rust's strict-bits encoder for `fuchsia.sysmem2`'s `zx.Rights` rejects unknown high bits (like
/// `0xFFFF_FFFF`), whereas sysmem's FIDL contract explicitly permits C++ clients to pass
/// `0xFFFF_FFFF` and computed masks such as `0xFFFF_FFFF & !ZX_RIGHT_WRITE`. Using the
/// wire-identical internal protocol preserves end-to-end integration coverage of those raw masks.
pub fn attach_token_raw_mask_v2(
    collection: CollectionV2,
    rights_attenuation_mask: u32,
    token_request: fidl::endpoints::ServerEnd<fsysmem2::BufferCollectionTokenMarker>,
) -> CollectionV2 {
    let raw =
        fsysmem2_internal::ServerBufferCollectionV2SynchronousProxy::new(collection.into_channel());
    raw.attach_token(fsysmem2_internal::ServerBufferCollectionV2AttachTokenRequest {
        rights_attenuation_mask: Some(rights_attenuation_mask),
        token_request: Some(token_request),
        ..Default::default()
    })
    .expect("raw AttachToken");
    CollectionV2::new(raw.into_channel())
}

/// Sends `CreateChildrenSync` with raw `u32` `rights_attenuation_masks` (such as
/// `0xFFFF_FFFF & !ZX_RIGHT_WRITE`) over an existing `GroupV2` channel using the wire-identical
/// `ServerBufferCollectionTokenGroupV2` protocol.
pub fn create_children_sync_raw_masks_v2(
    group: GroupV2,
    rights_attenuation_masks: Vec<u32>,
) -> (GroupV2, Result<Vec<ClientEnd<fsysmem2::BufferCollectionTokenMarker>>, fidl::Error>) {
    let raw = fsysmem2_internal::ServerBufferCollectionTokenGroupV2SynchronousProxy::new(
        group.into_channel(),
    );
    let res = raw
        .create_children_sync(
            &fsysmem2_internal::ServerBufferCollectionTokenGroupV2CreateChildrenSyncRequest {
                rights_attenuation_masks: Some(rights_attenuation_masks),
                ..Default::default()
            },
            INF,
        )
        .map(|resp| resp.tokens.unwrap_or_default());
    (GroupV2::new(raw.into_channel()), res)
}

pub fn set_picky_constraints_v2(collection: &CollectionV2, exact_buffer_size: u64) {
    assert_eq!(exact_buffer_size % zx::system_get_page_size() as u64, 0);
    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(exact_buffer_size),
            max_size_bytes: Some(exact_buffer_size),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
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
}

pub fn set_specific_constraints_v2(
    collection: &CollectionV2,
    exact_buffer_size: u64,
    min_buffer_count_for_camping: u32,
    physically_contiguous_required: bool,
) {
    assert_eq!(exact_buffer_size % zx::system_get_page_size() as u64, 0);
    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(min_buffer_count_for_camping),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(exact_buffer_size),
            max_size_bytes: Some(exact_buffer_size),
            physically_contiguous_required: Some(physically_contiguous_required),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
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
}

#[derive(Clone, Copy, Debug)]
pub struct Format {
    pub pixel_format: Option<fimages2::PixelFormat>,
    pub pixel_format_modifier: Option<fimages2::PixelFormatModifier>,
}

impl Format {
    pub const fn new(
        pixel_format: Option<fimages2::PixelFormat>,
        pixel_format_modifier: Option<fimages2::PixelFormatModifier>,
    ) -> Self {
        Self { pixel_format, pixel_format_modifier }
    }
}

pub fn set_pixel_format_modifier_constraints_v2(
    collection: &CollectionV2,
    formats: &[Format],
    has_buffer_usage: bool,
    use_only_format_array: bool,
    is_alpha_present: Option<bool>,
) {
    let usage = if has_buffer_usage {
        fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }
    } else {
        fsysmem2::BufferUsage { none: Some(fsysmem2::NONE_USAGE), ..Default::default() }
    };

    let mut image_format_constraints = fsysmem2::ImageFormatConstraints {
        color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
        min_size: Some(fmath::SizeU { width: 256, height: 256 }),
        is_alpha_present,
        ..Default::default()
    };

    let mut i = 0;
    if !formats.is_empty() && !use_only_format_array {
        image_format_constraints.pixel_format = formats[i].pixel_format;
        image_format_constraints.pixel_format_modifier = formats[i].pixel_format_modifier;
        i += 1;
    }
    for format in &formats[i..] {
        // Caller must set all optionals beyond index 0.
        let pf = format.pixel_format.expect("pixel_format must be set beyond index 0");
        let pfm =
            format.pixel_format_modifier.expect("pixel_format_modifier must be set beyond index 0");
        image_format_constraints.pixel_format_and_modifiers.get_or_insert_with(Vec::new).push(
            fsysmem2::PixelFormatAndModifier { pixel_format: pf, pixel_format_modifier: pfm },
        );
    }

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(usage),
        min_buffer_count_for_camping: Some(1),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(zx::system_get_page_size() as u64),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            ..Default::default()
        }),
        image_format_constraints: Some(vec![image_format_constraints]),
        ..Default::default()
    };
    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");
}

pub fn set_empty_constraints_v2(collection: &CollectionV2) {
    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints::default()),
            ..Default::default()
        })
        .expect("SetConstraints empty");
}

pub fn make_min_camping_constraints_v2(
    min_buffer_count_for_camping: u32,
    max_buffer_count: u32,
) -> fsysmem2::BufferCollectionConstraints {
    let page_size = zx::system_get_page_size() as u64;
    fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(min_buffer_count_for_camping),
        max_buffer_count: if max_buffer_count != 0 { Some(max_buffer_count) } else { None },
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(page_size),
            max_size_bytes: Some(page_size),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub fn set_min_camping_constraints_v2(
    collection: &CollectionV2,
    min_buffer_count_for_camping: u32,
    max_buffer_count: u32,
) {
    let constraints =
        make_min_camping_constraints_v2(min_buffer_count_for_camping, max_buffer_count);
    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");
}

pub fn set_heap_constraints_v2(
    collection: &CollectionV2,
    heap_types: &[&str],
    support_cpu_and_ram: bool,
    support_inaccessible: bool,
) {
    let page_size = zx::system_get_page_size() as u64;
    let permitted_heaps = if heap_types.is_empty() {
        None
    } else {
        Some(heap_types.iter().map(|ht| sysmem_version::make_heap(*ht, 0)).collect())
    };
    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
            ..Default::default()
        }),
        min_buffer_count: Some(1),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(page_size),
            max_size_bytes: Some(page_size),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(support_cpu_and_ram),
            cpu_domain_supported: Some(support_cpu_and_ram),
            inaccessible_domain_supported: Some(support_inaccessible),
            permitted_heaps,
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
}

/// Compares two `BufferCollectionInfo` structs for equality ignoring VMO handles.
pub fn equal_buffer_collection_info(
    lhs: &fsysmem2::BufferCollectionInfo,
    rhs: &fsysmem2::BufferCollectionInfo,
) -> bool {
    let clone_lhs =
        sysmem_version::v2_clone_buffer_collection_info(lhs, zx::Rights::NONE).expect("clone lhs");
    let clone_rhs =
        sysmem_version::v2_clone_buffer_collection_info(rhs, zx::Rights::NONE).expect("clone rhs");
    clone_lhs == clone_rhs
}

pub fn attach_token_succeeds_v2(
    attach_timing: AttachTiming,
    mut modify_constraints_initiator: impl FnMut(&mut fsysmem2::BufferCollectionConstraints),
    mut modify_constraints_participant: impl FnMut(&mut fsysmem2::BufferCollectionConstraints),
    mut modify_constraints_attached: impl FnMut(&mut fsysmem2::BufferCollectionConstraints),
    mut verify_info: impl FnMut(&mut fsysmem2::BufferCollectionInfo),
    expected_buffer_count: u32,
) -> bool {
    let attach_before_also = !matches!(attach_timing, AttachTiming::AfterAllocation);
    let fail_attached_early = matches!(attach_timing, AttachTiming::BeforeAllocationFailEarly);
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");

    let (token_client_1, token_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    // Client 1 creates a token and new LogicalBufferCollection using AllocateSharedCollection().
    allocator
        .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
            token_request: Some(token_server_1),
            ..Default::default()
        })
        .expect("AllocateSharedCollection");

    let (token_client_2, token_server_2) =
        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
    // Client 1 duplicates its token and gives the duplicate to client 2 (this test is single proc,
    // so both clients are coming from this client process - normally the two clients would be in
    // separate processes with token_client_2 transferred to another participant).
    let token_1 = TokenV2::new(token_client_1.into_channel());
    token_1
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(token_server_2),
            ..Default::default()
        })
        .expect("token_1 Duplicate");

    // Client 3 is attached later.
    let (collection_client_1, collection_server_1) =
        create_endpoints::<fsysmem2::BufferCollectionMarker>();
    let collection_1 = CollectionV2::new(collection_client_1.into_channel());

    let token_1_client_end = ClientEnd::new(token_1.into_channel());
    assert!(!token_1_client_end.channel().is_invalid());
    allocator
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(token_1_client_end),
            buffer_collection_request: Some(collection_server_1),
            ..Default::default()
        })
        .expect("BindSharedCollection 1");

    let mut constraints_1 = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(3),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            // This min_size_bytes is intentionally too small to hold the min_size width and height
            // in NV12 format.
            min_size_bytes: Some(64 * 1024),
            // Allow a max that's just large enough to accommodate the size implied by the min frame
            // size and PixelFormat.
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

    let mut constraints_2 = constraints_1.clone();
    // Modify constraints_2 to require double the width and height.
    constraints_2.image_format_constraints.as_mut().unwrap()[0].min_size =
        Some(fmath::SizeU { width: 512, height: 512 });

    modify_constraints_initiator(&mut constraints_1);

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

    // Just because we can, perform this sync as late as possible, just before the
    // BindSharedCollection() via allocator_2. Without this Sync(), the BindSharedCollection() might
    // arrive at the server before the Duplicate() that delivered the server end of token_client_2
    // to sysmem, which would cause sysmem to not recognize the token.
    collection_1.sync(INF).expect("collection_1 Sync");

    assert!(!token_client_2.channel().is_invalid());
    allocator_2
        .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
            token: Some(token_client_2),
            buffer_collection_request: Some(collection_server_2),
            ..Default::default()
        })
        .expect("BindSharedCollection 2");

    // Not all constraints have been input, so the buffers haven't been allocated yet.
    let check_1 = collection_1.check_all_buffers_allocated(INF).expect("check_1 FIDL");
    assert_eq!(check_1, Err(fsysmem2::Error::Pending));
    let check_2 = collection_2.check_all_buffers_allocated(INF).expect("check_2 FIDL");
    assert_eq!(check_2, Err(fsysmem2::Error::Pending));

    let mut token_client_3: Option<ClientEnd<fsysmem2::BufferCollectionTokenMarker>> = None;

    let use_collection_2_to_attach_token_3 =
        |token_client_3: &mut Option<ClientEnd<fsysmem2::BufferCollectionTokenMarker>>| {
            *token_client_3 = None;
            let (client, server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
            collection_2
                .attach_token(fsysmem2::BufferCollectionAttachTokenRequest {
                    rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                    token_request: Some(server),
                    ..Default::default()
                })
                .expect("collection_2 AttachToken");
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
    let mut constraints_3 = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            cpu_domain_supported: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    modify_constraints_attached(&mut constraints_3);

    let mut collection_3: Option<CollectionV2> = None;

    let collection_client_3_set_constraints =
        |token_client_3: &mut Option<ClientEnd<fsysmem2::BufferCollectionTokenMarker>>,
         collection_3: &mut Option<CollectionV2>| {
            if let Some(old_c3) = collection_3.take() {
                let (client_end, server_end) = zx::EventPair::create();
                old_c3
                    .attach_node_tracking(fsysmem2::NodeAttachNodeTrackingRequest {
                        server_end: Some(server_end),
                        ..Default::default()
                    })
                    .expect("collection_3 AttachNodeTracking");
                // This will async trigger the server to clean up collection_3.
                drop(old_c3);
                client_end
                    .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, INF)
                    .to_result()
                    .expect("wait for old collection_3 teardown");
                // Now we know that the old collection_3 has been fully torn down server-side.
            }
            debug_assert!(collection_3.is_none());

            let (c3_client, c3_server) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
            let c3 = CollectionV2::new(c3_client.into_channel());
            let tok3 = token_client_3.take().expect("token_client_3 must be set");
            allocator_2
                .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                    token: Some(tok3),
                    buffer_collection_request: Some(c3_server),
                    ..Default::default()
                })
                .expect("BindSharedCollection 3");
            c3.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints_3.clone()),
                ..Default::default()
            })
            .expect("collection_3 SetConstraints");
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
    collection_2
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints_2),
            ..Default::default()
        })
        .expect("collection_2 SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due to any step above
    // failing async.
    let allocate_result_1 = collection_1
        .wait_for_all_buffers_allocated(INF)
        .expect("collection_1 WaitForAllBuffersAllocated FIDL")
        .expect("collection_1 WaitForAllBuffersAllocated domain");

    assert_eq!(collection_1.check_all_buffers_allocated(INF).expect("check_good_1"), Ok(()));
    assert_eq!(collection_2.check_all_buffers_allocated(INF).expect("check_good_2"), Ok(()));

    let allocate_result_2 = collection_2
        .wait_for_all_buffers_allocated(INF)
        .expect("collection_2 WaitForAllBuffersAllocated FIDL")
        .expect("collection_2 WaitForAllBuffersAllocated domain");

    // buffer_collection_info_1 and buffer_collection_info_2 should be exactly equal except their
    // non-zero handle values, which should be different. We verify the handle values then check
    // that the structs are exactly the same with handle values cleared out.
    let mut buffer_collection_info_1 = allocate_result_1.buffer_collection_info.unwrap();
    let mut buffer_collection_info_2 = allocate_result_2.buffer_collection_info.unwrap();
    let mut buffer_collection_info_3 = fsysmem2::BufferCollectionInfo::default();

    let bufs_1 = buffer_collection_info_1.buffers.as_ref().unwrap();
    let bufs_2 = buffer_collection_info_2.buffers.as_ref().unwrap();
    assert_eq!(bufs_1.len(), bufs_2.len());
    for (b1, b2) in bufs_1.iter().zip(bufs_2.iter()) {
        let v1 = b1.vmo.as_ref().unwrap();
        let v2 = b2.vmo.as_ref().unwrap();
        assert!(!v1.is_invalid());
        assert!(!v2.is_invalid());
        // The handle values must be different.
        assert_ne!(v1.raw_handle(), v2.raw_handle());
        // For now, the koid(s) are expected to be equal. This is not a fundamental check, in that
        // sysmem could legitimately change in future to vend separate child VMOs (of the same
        // portion of a non-copy-on-write parent VMO) to the two participants and that would still
        // be potentially valid overall.
        assert_eq!(v1.koid().expect("v1 koid"), v2.koid().expect("v2 koid"));
    }

    // Verify that buffer_collection_info_1 paid attention to constraints_2, and that
    // buffer_collection_info_2 makes sense. This also indirectly confirms that
    // buffer_collection_info_3 paid attention to constraints_2.
    assert_eq!(bufs_1.len(), expected_buffer_count as usize);
    let settings_1 = buffer_collection_info_1.settings.as_ref().unwrap();
    let buf_settings_1 = settings_1.buffer_settings.as_ref().unwrap();
    // The size should be sufficient for the whole NV12 frame, not just min_size_bytes.
    assert!(buf_settings_1.size_bytes.unwrap() >= (512 * 512) * 3 / 2);
    assert!(!buf_settings_1.is_physically_contiguous.unwrap());
    assert!(!buf_settings_1.is_secure.unwrap());
    // We specified image_format_constraints so the result must also have image_format_constraints.
    assert!(settings_1.image_format_constraints.is_some());

    let size_bytes_setting_1 = buf_settings_1.size_bytes.unwrap();
    let size_bytes_setting_2 = buffer_collection_info_2
        .settings
        .as_ref()
        .unwrap()
        .buffer_settings
        .as_ref()
        .unwrap()
        .size_bytes
        .unwrap();
    for (b1, b2) in bufs_1.iter().zip(bufs_2.iter()) {
        let v1 = b1.vmo.as_ref().unwrap();
        let v2 = b2.vmo.as_ref().unwrap();
        let size_bytes_1 = v1.get_size().expect("v1 get_size");
        let size_bytes_2 = v2.get_size().expect("v2 get_size");
        // The vmo has room for the nominal size of the portion of the VMO the client can use.
        assert!(b1.vmo_usable_start.unwrap() + size_bytes_setting_1 <= size_bytes_1);
        assert!(b2.vmo_usable_start.unwrap() + size_bytes_setting_2 <= size_bytes_2);
    }

    if attach_before_also && collection_3.is_none() {
        // We already failed collection_3 early, so AttachToken() can't succeed, but we've checked
        // that initial allocation did succeed despite the pre-allocation failure of client 3.
        return false;
    }

    if attach_before_also {
        match collection_3.as_ref().unwrap().wait_for_all_buffers_allocated(INF) {
            Ok(Ok(_)) => {}
            _ => return false,
        }
    }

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

        let allocate_result_3 =
            match collection_3.as_ref().unwrap().wait_for_all_buffers_allocated(INF) {
                Ok(Ok(r)) => r,
                _ => return false,
            };
        buffer_collection_info_3 = allocate_result_3.buffer_collection_info.unwrap();
        let bufs_1 = buffer_collection_info_1.buffers.as_ref().unwrap();
        let bufs_2 = buffer_collection_info_2.buffers.as_ref().unwrap();
        let bufs_3 = buffer_collection_info_3.buffers.as_ref().unwrap();
        assert_eq!(bufs_3.len(), bufs_1.len());

        for idx in 0..bufs_1.len() {
            assert_eq!(bufs_1[idx].vmo.is_some(), bufs_3[idx].vmo.is_some());
            if let (Some(v1), Some(v2), Some(v3)) =
                (&bufs_1[idx].vmo, &bufs_2[idx].vmo, &bufs_3[idx].vmo)
            {
                // The handle values must be different.
                assert_ne!(v1.raw_handle(), v3.raw_handle());
                assert_ne!(v2.raw_handle(), v3.raw_handle());
                assert_eq!(v1.koid().expect("v1 koid"), v3.koid().expect("v3 koid"));
            }
        }
    }

    verify_info(&mut buffer_collection_info_1);

    // Clear out vmo handles and compare all three collections.
    for b in buffer_collection_info_1.buffers.as_mut().unwrap() {
        b.vmo = None;
    }
    for b in buffer_collection_info_2.buffers.as_mut().unwrap() {
        b.vmo = None;
    }
    for b in buffer_collection_info_3.buffers.as_mut().unwrap() {
        b.vmo = None;
    }

    assert!(equal_buffer_collection_info(&buffer_collection_info_1, &buffer_collection_info_2));
    assert!(equal_buffer_collection_info(&buffer_collection_info_1, &buffer_collection_info_3));

    true
}

pub fn has_alpha_or_x(pixel_format: fimages2::PixelFormat) -> bool {
    assert_ne!(pixel_format, fimages2::PixelFormat::DoNotCare);
    assert_ne!(pixel_format, fimages2::PixelFormat::Invalid);
    match pixel_format {
        fimages2::PixelFormat::R8G8B8A8
        | fimages2::PixelFormat::B8G8R8A8
        | fimages2::PixelFormat::R2G2B2X2
        | fimages2::PixelFormat::A2R10G10B10
        | fimages2::PixelFormat::A2B10G10R10 => true,
        fimages2::PixelFormat::I420
        | fimages2::PixelFormat::M420
        | fimages2::PixelFormat::Nv12
        | fimages2::PixelFormat::Yuy2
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
        other => panic!("has_alpha_or_x missing case for value: {}", other.into_primitive()),
    }
}

/// Returns an example valid `ColorSpace` for `pixel_format` in tests.
///
/// Single-channel formats (`R8`, `L8`, `R16`) can also carry Y-only data (and `Passthrough`), even
/// though this helper returns `Srgb` as a valid default.
pub fn default_test_color_space(pixel_format: fimages2::PixelFormat) -> fimages2::ColorSpace {
    assert_ne!(pixel_format, fimages2::PixelFormat::DoNotCare);
    assert_ne!(pixel_format, fimages2::PixelFormat::Invalid);
    match pixel_format {
        fimages2::PixelFormat::P010 => fimages2::ColorSpace::Rec2100,
        fimages2::PixelFormat::I420
        | fimages2::PixelFormat::M420
        | fimages2::PixelFormat::Nv12
        | fimages2::PixelFormat::Yuy2
        | fimages2::PixelFormat::Yv12 => fimages2::ColorSpace::Rec709,
        fimages2::PixelFormat::R8G8B8A8
        | fimages2::PixelFormat::B8G8R8A8
        | fimages2::PixelFormat::R2G2B2X2
        | fimages2::PixelFormat::A2R10G10B10
        | fimages2::PixelFormat::A2B10G10R10
        | fimages2::PixelFormat::B8G8R8
        | fimages2::PixelFormat::R5G6B5
        | fimages2::PixelFormat::R3G3B2
        | fimages2::PixelFormat::R8
        | fimages2::PixelFormat::R8G8
        | fimages2::PixelFormat::R8G8B8
        | fimages2::PixelFormat::R16
        | fimages2::PixelFormat::L8 => fimages2::ColorSpace::Srgb,
        other => {
            panic!("default_test_color_space missing case for value: {}", other.into_primitive())
        }
    }
}
