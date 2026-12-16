// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::helpers::{
    CollectionV1, GroupV1, INF, SAME_RIGHTS_U32, TokenV1, attach_token_succeeds_v1,
    check_group_alive_v1, check_token_alive_v1, connect_to_sysmem_service_v1,
    create_group_under_token_v1, create_initial_token_v1, create_token_under_group_v1,
    create_token_under_token_v1, default_v1_constraints, make_single_participant_collection_v1,
    set_default_collection_name_v1, verify_connectivity_v1,
};
use fidl::endpoints::{ClientEnd, create_endpoints};
use fidl_fuchsia_sysmem as fsysmem;
use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng as _};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::ops::Bound;
use std::rc::Rc;
use sysmem_test_common::{
    AttachTiming, SecureVmoReadTester, is_board_with_amlogic_secure,
    is_board_with_amlogic_secure_vdec, nanosleep_duration, serial_test_lock,
};

fn single_heap_permitted(heap: fsysmem::HeapType) -> [fsysmem::HeapType; 32] {
    let mut heaps = [fsysmem::HeapType::SystemRam; 32];
    heaps[0] = heap;
    heaps
}

fn verify_amlogic_secure_allocations_v1() {
    for _ in 0..64u32 {
        let collection =
            make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

        let mut constraints = default_v1_constraints();
        constraints.usage.video = fsysmem::VIDEO_USAGE_HW_DECODER;
        const BUFFER_COUNT: u32 = 4;
        constraints.min_buffer_count_for_camping = BUFFER_COUNT;
        constraints.has_buffer_memory_constraints = true;
        const BUFFER_SIZE_BYTES: u32 = 64 * 1024;
        constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
            min_size_bytes: BUFFER_SIZE_BYTES,
            max_size_bytes: 128 * 1024,
            physically_contiguous_required: true,
            secure_required: true,
            ram_domain_supported: false,
            cpu_domain_supported: false,
            inaccessible_domain_supported: true,
            heap_permitted_count: 1,
            heap_permitted: single_heap_permitted(fsysmem::HeapType::AmlogicSecure),
        };
        debug_assert_eq!(constraints.image_format_constraints_count, 0);

        collection.set_constraints(true, &constraints).expect("SetConstraints");

        // This is the first round-trip to/from sysmem. A failure here can be due
        // to any step above failing async.
        let (status, mut buffer_collection_info) =
            collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
        zx::Status::ok(status).expect("WaitForBuffersAllocated status");

        assert_eq!(buffer_collection_info.buffer_count, BUFFER_COUNT);
        assert_eq!(buffer_collection_info.settings.buffer_settings.size_bytes, BUFFER_SIZE_BYTES);
        assert!(buffer_collection_info.settings.buffer_settings.is_physically_contiguous);
        assert!(buffer_collection_info.settings.buffer_settings.is_secure);
        assert_eq!(
            buffer_collection_info.settings.buffer_settings.coherency_domain,
            fsysmem::CoherencyDomain::Inaccessible
        );
        assert_eq!(
            buffer_collection_info.settings.buffer_settings.heap,
            fsysmem::HeapType::AmlogicSecure
        );
        assert!(!buffer_collection_info.settings.has_image_format_constraints);

        for (i, buffer) in buffer_collection_info.buffers.iter().enumerate() {
            if i < BUFFER_COUNT as usize {
                let vmo = buffer.vmo.as_ref().expect("expected valid VMO handle");
                let size_bytes = vmo.get_size().expect("vmo.get_size");
                assert_eq!(size_bytes, u64::from(BUFFER_SIZE_BYTES));
            } else {
                assert!(buffer.vmo.is_none());
            }
        }

        let the_vmo = buffer_collection_info.buffers[0].vmo.take().expect("buffer 0 vmo");
        let tester = SecureVmoReadTester::from_owned_vmo(the_vmo);
        tester.assert_cannot_read_secure();
    }
}

#[cfg_attr(test, test)]
pub(crate) fn heap_amlogic_secure_v1() {
    let _serial = serial_test_lock();
    if !is_board_with_amlogic_secure() {
        return;
    }

    verify_amlogic_secure_allocations_v1();
}

#[cfg_attr(test, test)]
pub(crate) fn heap_amlogic_secure_mini_stress_v1() {
    let _serial = serial_test_lock();
    if !is_board_with_amlogic_secure() {
        return;
    }

    // 256 64 KiB chunks, and well below protected_memory_size, even accounting for fragmentation.
    const BLOCK_SIZE: u32 = 64 * 1024;
    const TOTAL_SIZE_THRESHOLD: u32 = 256 * BLOCK_SIZE;

    // For generating different sequences of random ranges, but still being able to easily repro any
    // failure by putting the u64 seed inside `Some(...)` here.
    const FORCED_SEED: Option<u64> = None;
    let seed = FORCED_SEED.unwrap_or_else(rand::random::<u64>);

    // Buffers aren't required to be block aligned.
    const MAX_BUFFER_SIZE: u32 = 4 * BLOCK_SIZE;

    struct VmoEntry {
        size: u32,
        vmo: zx::Vmo,
    }

    struct MiniStressState {
        prng: StdRng,
        buffers: BTreeMap<(u32, u64), VmoEntry>,
        total_size: u32,
        next_id: u64,
    }

    impl MiniStressState {
        // Random enough for this test; buffers at the end of a big gap are more likely to be
        // selected, but that's fine since which buffers those are is also random due to random key
        // when the buffer is added; still, not claiming this is rigorously random.
        fn get_random_buffer_key(&mut self) -> Option<(u32, u64)> {
            if self.buffers.is_empty() {
                return None;
            }
            let key: u32 = self.prng.random();
            self.buffers
                .range((Bound::Excluded((key, u64::MAX)), Bound::Unbounded))
                .next()
                .map(|(k, _)| *k)
                .or_else(|| self.buffers.keys().next().copied())
        }

        fn add(&mut self) {
            let size = self
                .prng
                .random_range(1..=MAX_BUFFER_SIZE)
                .next_multiple_of(zx::system_get_page_size());
            self.total_size += size;

            let collection = make_single_participant_collection_v1()
                .expect("make_single_participant_collection_v1");
            let mut constraints = default_v1_constraints();
            constraints.usage.video = fsysmem::VIDEO_USAGE_HW_DECODER;
            const BUFFER_COUNT: u32 = 1;
            constraints.min_buffer_count_for_camping = 1;
            constraints.has_buffer_memory_constraints = true;
            constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
                min_size_bytes: size,
                max_size_bytes: size,
                physically_contiguous_required: true,
                secure_required: true,
                ram_domain_supported: false,
                cpu_domain_supported: false,
                inaccessible_domain_supported: true,
                heap_permitted_count: 1,
                heap_permitted: single_heap_permitted(fsysmem::HeapType::AmlogicSecure),
            };
            debug_assert_eq!(constraints.image_format_constraints_count, 0);

            collection.set_constraints(true, &constraints).expect("SetConstraints");

            // This is the first round-trip to/from sysmem. A failure here can be due
            // to any step above failing async.
            let (status, mut buffer_collection_info) =
                collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
            zx::Status::ok(status).expect("WaitForBuffersAllocated status");

            assert_eq!(buffer_collection_info.buffer_count, BUFFER_COUNT);
            assert_eq!(buffer_collection_info.settings.buffer_settings.size_bytes, size);
            assert!(buffer_collection_info.settings.buffer_settings.is_physically_contiguous);
            assert!(buffer_collection_info.settings.buffer_settings.is_secure);
            assert_eq!(
                buffer_collection_info.settings.buffer_settings.coherency_domain,
                fsysmem::CoherencyDomain::Inaccessible
            );
            assert_eq!(
                buffer_collection_info.settings.buffer_settings.heap,
                fsysmem::HeapType::AmlogicSecure
            );
            assert!(!buffer_collection_info.settings.has_image_format_constraints);
            assert_eq!(buffer_collection_info.buffers[0].vmo_usable_start, 0);

            let buffer = buffer_collection_info.buffers[0].vmo.take().expect("buffer 0 vmo");
            let key: u32 = self.prng.random();
            let id = self.next_id;
            self.next_id += 1;
            self.buffers.insert((key, id), VmoEntry { size, vmo: buffer });
        }

        fn remove(&mut self) {
            let key = self.get_random_buffer_key().expect("expected non-empty buffers");
            let entry = self.buffers.remove(&key).expect("random buffer present");
            self.total_size -= entry.size;
        }

        fn check_random_buffer_page(&mut self) {
            let key = self.get_random_buffer_key().expect("expected non-empty buffers");
            let tester = SecureVmoReadTester::from_vmo_ref(&self.buffers[&key].vmo);
            tester.assert_cannot_read_secure();
        }
    }

    let mut state = MiniStressState {
        prng: StdRng::seed_from_u64(seed),
        buffers: BTreeMap::new(),
        total_size: 0,
        next_id: 0,
    };

    const ITERATIONS: u32 = 1000;
    for i in 0..ITERATIONS {
        if i % 100 == 0 {
            println!("iteration: {i}");
        }
        while state.total_size > TOTAL_SIZE_THRESHOLD {
            state.remove();
        }
        let roll: u32 = state.prng.random_range(0..=104);
        match roll {
            // add
            0..=48 => {
                if state.total_size < TOTAL_SIZE_THRESHOLD {
                    state.add();
                }
            }
            // fill
            49 => {
                while state.total_size < TOTAL_SIZE_THRESHOLD {
                    state.add();
                }
            }
            // remove
            50..=98 => {
                if state.total_size != 0 {
                    state.remove();
                }
            }
            // clear
            99 => {
                while state.total_size != 0 {
                    state.remove();
                }
            }
            100..=104 => {
                if state.total_size != 0 {
                    state.check_random_buffer_page();
                }
            }
            _ => unreachable!(),
        }
    }

    // Keep `state` alive across `verify_amlogic_secure_allocations_v1()` so the secure VMOs
    // remaining in `state.buffers` stay allocated during the post-stress allocation loop.
    verify_amlogic_secure_allocations_v1();
    drop(state);
}

#[cfg_attr(test, test)]
pub(crate) fn heap_amlogic_secure_only_supports_inaccessible_v1() {
    let _serial = serial_test_lock();
    if !is_board_with_amlogic_secure() {
        return;
    }

    let domains = [
        fsysmem::CoherencyDomain::Cpu,
        fsysmem::CoherencyDomain::Ram,
        fsysmem::CoherencyDomain::Inaccessible,
    ];

    for domain in domains {
        let collection =
            make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

        let mut constraints = default_v1_constraints();
        constraints.usage.video = fsysmem::VIDEO_USAGE_HW_DECODER;
        const BUFFER_COUNT: u32 = 4;
        constraints.min_buffer_count_for_camping = BUFFER_COUNT;
        constraints.has_buffer_memory_constraints = true;
        const BUFFER_SIZE_BYTES: u32 = 64 * 1024;
        constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
            min_size_bytes: BUFFER_SIZE_BYTES,
            max_size_bytes: 128 * 1024,
            physically_contiguous_required: true,
            secure_required: true,
            ram_domain_supported: domain == fsysmem::CoherencyDomain::Ram,
            cpu_domain_supported: domain == fsysmem::CoherencyDomain::Cpu,
            inaccessible_domain_supported: domain == fsysmem::CoherencyDomain::Inaccessible,
            heap_permitted_count: 1,
            heap_permitted: single_heap_permitted(fsysmem::HeapType::AmlogicSecure),
        };
        debug_assert_eq!(constraints.image_format_constraints_count, 0);
        collection.set_constraints(true, &constraints).expect("SetConstraints");

        let allocate_result = collection.wait_for_buffers_allocated(INF);

        if domain == fsysmem::CoherencyDomain::Inaccessible {
            // This is the first round-trip to/from sysmem. A failure here can be due
            // to any step above failing async.
            let (status, buffer_collection_info) =
                allocate_result.expect("WaitForBuffersAllocated");
            zx::Status::ok(status).expect("WaitForBuffersAllocated status");

            assert_eq!(buffer_collection_info.buffer_count, BUFFER_COUNT);
            assert_eq!(
                buffer_collection_info.settings.buffer_settings.size_bytes,
                BUFFER_SIZE_BYTES
            );
            assert!(buffer_collection_info.settings.buffer_settings.is_physically_contiguous);
            assert!(buffer_collection_info.settings.buffer_settings.is_secure);
            assert_eq!(
                buffer_collection_info.settings.buffer_settings.coherency_domain,
                fsysmem::CoherencyDomain::Inaccessible
            );
            assert_eq!(
                buffer_collection_info.settings.buffer_settings.heap,
                fsysmem::HeapType::AmlogicSecure
            );
            assert!(!buffer_collection_info.settings.has_image_format_constraints);
        } else {
            assert!(
                allocate_result.is_err() || allocate_result.as_ref().unwrap().0 != zx::sys::ZX_OK,
                "Sysmem should not allocate memory from secure heap with coherency domain {domain:?}"
            );
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn heap_amlogic_secure_vdec_v1() {
    let _serial = serial_test_lock();
    if !is_board_with_amlogic_secure_vdec() {
        return;
    }

    for _ in 0..64u32 {
        let collection =
            make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

        let mut constraints = default_v1_constraints();
        constraints.usage.video =
            fsysmem::VIDEO_USAGE_DECRYPTOR_OUTPUT | fsysmem::VIDEO_USAGE_HW_DECODER;
        const BUFFER_COUNT: u32 = 4;
        constraints.min_buffer_count_for_camping = BUFFER_COUNT;
        constraints.has_buffer_memory_constraints = true;
        const BUFFER_SIZE_BYTES: u32 = 64 * 1024 - 1;
        constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
            min_size_bytes: BUFFER_SIZE_BYTES,
            max_size_bytes: 128 * 1024,
            physically_contiguous_required: true,
            secure_required: true,
            ram_domain_supported: false,
            cpu_domain_supported: false,
            inaccessible_domain_supported: true,
            heap_permitted_count: 1,
            heap_permitted: single_heap_permitted(fsysmem::HeapType::AmlogicSecureVdec),
        };
        debug_assert_eq!(constraints.image_format_constraints_count, 0);
        collection.set_constraints(true, &constraints).expect("SetConstraints");

        // This is the first round-trip to/from sysmem. A failure here can be due
        // to any step above failing async.
        let (status, mut buffer_collection_info) =
            collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
        zx::Status::ok(status).expect("WaitForBuffersAllocated status");

        assert_eq!(buffer_collection_info.buffer_count, BUFFER_COUNT);
        assert_eq!(buffer_collection_info.settings.buffer_settings.size_bytes, BUFFER_SIZE_BYTES);
        assert!(buffer_collection_info.settings.buffer_settings.is_physically_contiguous);
        assert!(buffer_collection_info.settings.buffer_settings.is_secure);
        assert_eq!(
            buffer_collection_info.settings.buffer_settings.coherency_domain,
            fsysmem::CoherencyDomain::Inaccessible
        );
        assert_eq!(
            buffer_collection_info.settings.buffer_settings.heap,
            fsysmem::HeapType::AmlogicSecureVdec
        );
        assert!(!buffer_collection_info.settings.has_image_format_constraints);

        let expected_size =
            u64::from(BUFFER_SIZE_BYTES.next_multiple_of(zx::system_get_page_size()));
        for (i, buffer) in buffer_collection_info.buffers.iter().enumerate() {
            if i < BUFFER_COUNT as usize {
                let vmo = buffer.vmo.as_ref().expect("expected valid VMO handle");
                let size_bytes = vmo.get_size().expect("vmo.get_size");
                assert_eq!(size_bytes, expected_size);
            } else {
                assert!(buffer.vmo.is_none());
            }
        }

        let the_vmo = buffer_collection_info.buffers[0].vmo.take().expect("buffer 0 vmo");
        let tester = SecureVmoReadTester::from_owned_vmo(the_vmo);
        tester.assert_cannot_read_secure();
    }
}

#[cfg_attr(test, test)]
pub(crate) fn cpu_usage_and_inaccessible_domain_supported_succeeds_v1() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

    const BUFFER_COUNT: u32 = 3;
    const BUFFER_SIZE: u32 = 64 * 1024;
    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints.min_buffer_count_for_camping = BUFFER_COUNT;
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
        min_size_bytes: BUFFER_SIZE,
        max_size_bytes: 128 * 1024,
        physically_contiguous_required: false,
        secure_required: false,
        ram_domain_supported: false,
        cpu_domain_supported: true,
        inaccessible_domain_supported: true,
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

    assert_eq!(buffer_collection_info.buffer_count, BUFFER_COUNT);
    assert_eq!(buffer_collection_info.settings.buffer_settings.size_bytes, BUFFER_SIZE);
    assert!(!buffer_collection_info.settings.buffer_settings.is_physically_contiguous);
    assert!(!buffer_collection_info.settings.buffer_settings.is_secure);
    assert_eq!(
        buffer_collection_info.settings.buffer_settings.coherency_domain,
        fsysmem::CoherencyDomain::Cpu
    );
    assert!(!buffer_collection_info.settings.has_image_format_constraints);

    for (i, buffer) in buffer_collection_info.buffers.iter().enumerate() {
        if i < BUFFER_COUNT as usize {
            let vmo = buffer.vmo.as_ref().expect("expected valid VMO handle");
            let size_bytes = vmo.get_size().expect("vmo.get_size");
            assert_eq!(size_bytes, u64::from(BUFFER_SIZE));
        } else {
            assert!(buffer.vmo.is_none());
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn allocated_buffer_zero_in_ram_v1() {
    let _serial = serial_test_lock();
    const BUFFER_COUNT: u32 = 1;
    // Since we're reading from buffer start to buffer end, let's not allocate too large a buffer,
    // since perhaps that'd hide problems if the cache flush is missing in sysmem.
    const BUFFER_SIZE: u32 = 64 * 1024;
    const ITERATION_COUNT: u32 = 200;

    let zero_buffer = vec![0u8; BUFFER_SIZE as usize];
    let mut tmp_buffer = vec![0u8; BUFFER_SIZE as usize];
    for _ in 0..ITERATION_COUNT {
        let collection =
            make_single_participant_collection_v1().expect("make_single_participant_collection_v1");

        let mut constraints = default_v1_constraints();
        constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
        constraints.min_buffer_count_for_camping = BUFFER_COUNT;
        constraints.has_buffer_memory_constraints = true;
        constraints.buffer_memory_constraints = fsysmem::BufferMemoryConstraints {
            min_size_bytes: BUFFER_SIZE,
            max_size_bytes: BUFFER_SIZE,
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
        let (status, mut buffer_collection_info) =
            collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
        zx::Status::ok(status).expect("WaitForBuffersAllocated status");

        // We intentionally don't check a bunch of stuff here. We assume that sysmem allocated
        // BUFFER_COUNT (1) buffer of BUFFER_SIZE (64 KiB). That way we're comparing ASAP after
        // buffer allocation, in case that helps catch any failure to actually zero in RAM. Ideally
        // we'd read using a DMA in this test instead of using CPU reads, but that wouldn't be a
        // portable test.
        let vmo = buffer_collection_info.buffers[0].vmo.take().expect("buffer 0 vmo");

        // Before we read from the VMO, we need to invalidate cache for the VMO. We do this via a
        // syscall since it seems like mapping would have a greater chance of doing a fence.
        // Unfortunately none of these steps are guaranteed not to hide a problem with flushing or
        // fence in sysmem...
        vmo.op_range(zx::VmoOp::CACHE_INVALIDATE, 0, u64::from(BUFFER_SIZE))
            .expect("vmo op_range CACHE_INVALIDATE");

        // Read using a syscall instead of mapping, just in case mapping would do a bigger fence.
        vmo.read(&mut tmp_buffer, 0).expect("vmo read");

        // Any non-zero bytes could be a problem with sysmem's zeroing, or cache flushing, or
        // fencing of the flush (depending on whether a given architecture is willing to cancel a
        // cache line flush on later cache line invalidate, which would seem at least somewhat
        // questionable, and may not be a thing). This not catching a problem doesn't mean there are
        // no problems, so that's why we loop ITERATION_COUNT times to see if we can detect a
        // problem.
        assert_eq!(zero_buffer, tmp_buffer);

        // These should be noticed by sysmem before we've allocated enough space in the loop to
        // cause any trouble allocating:
        // drop(vmo)
        // drop(collection)
    }
}

// Test that most image format constraints don't need to be specified.
#[cfg_attr(test, test)]
pub(crate) fn default_attributes_v1() {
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
    image_constraints.required_max_coded_width = 512;
    image_constraints.required_max_coded_height = 1024;

    collection.set_constraints(true, &constraints).expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let (status, buffer_collection_info) =
        collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
    zx::Status::ok(status).expect("WaitForBuffersAllocated status");

    let vmo_size = buffer_collection_info.buffers[0]
        .vmo
        .as_ref()
        .expect("buffer 0 vmo")
        .get_size()
        .expect("vmo.get_size");

    // The buffer must be able to hold an image that's at least 512x1024 NV12, due to the required
    // max sizes above.
    assert!(512 * 1024 * 3 / 2 <= vmo_size);
}

// Check that the server validates how many image format constraints there are.
#[cfg_attr(test, test)]
pub(crate) fn too_many_formats_v1() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");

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

    let mut constraints = default_v1_constraints();
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ_OFTEN | fsysmem::CPU_USAGE_WRITE_OFTEN;
    constraints.min_buffer_count_for_camping = 1;
    constraints.has_buffer_memory_constraints = false;
    constraints.image_format_constraints_count = 100;
    for image_constraints in &mut constraints.image_format_constraints {
        image_constraints.pixel_format.type_ = fsysmem::PixelFormatType::Nv12;
        image_constraints.pixel_format.has_format_modifier = true;
        image_constraints.pixel_format.format_modifier.value = fsysmem::FORMAT_MODIFIER_LINEAR;
        image_constraints.color_spaces_count = 1;
        image_constraints.color_space[0] =
            fsysmem::ColorSpace { type_: fsysmem::ColorSpaceType::Rec709 };
        image_constraints.required_max_coded_width = 512;
        image_constraints.required_max_coded_height = 1024;
    }

    collection.set_constraints(true, &constraints).expect("SetConstraints");

    let allocate_result = collection.wait_for_buffers_allocated(INF);
    assert!(allocate_result.is_err());

    verify_connectivity_v1(&allocator).expect("verify_connectivity_v1");
}

// Check that the server checks for min_buffer_count too large.
#[cfg_attr(test, test)]
pub(crate) fn too_many_buffers_v1() {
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
    constraints.has_buffer_memory_constraints = true;
    constraints.buffer_memory_constraints.min_size_bytes = zx::system_get_page_size();
    constraints.min_buffer_count =
        1024 * 1024 * 1024 / constraints.buffer_memory_constraints.min_size_bytes;
    constraints.buffer_memory_constraints.cpu_domain_supported = true;
    constraints.usage.cpu = fsysmem::CPU_USAGE_READ;
    collection.set_constraints(true, &constraints).expect("SetConstraints");

    let allocation_result = collection.wait_for_buffers_allocated(INF);
    assert!(allocation_result.is_err());

    verify_connectivity_v1(&allocator).expect("verify_connectivity_v1");
}

fn run_basic_allocation_v1(
    mut modify_constraints: impl FnMut(&mut fsysmem::BufferCollectionConstraints),
) -> bool {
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

    modify_constraints(&mut constraints);
    collection.set_constraints(true, &constraints).expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due
    // to any step above failing async.
    let (status, mut buffer_collection_info) = match collection.wait_for_buffers_allocated(INF) {
        Ok(res) => res,
        Err(err) => {
            println!("WaitForBuffersAllocated failed - err: {err:?}");
            return false;
        }
    };

    if status != zx::sys::ZX_OK {
        println!("WaitForBuffersAllocated failed - allocation_status: {status}");
        return false;
    }

    // Check if the contents in allocated VMOs are already filled with zero.
    // If the allocated VMO is readable, then we would expect it could be cleared by sysmem;
    // otherwise we just skip this check.
    let allocated_vmo = buffer_collection_info.buffers[0].vmo.take().expect("buffer 0 vmo");
    let vmo_size = match allocated_vmo.get_size() {
        Ok(size) => size as usize,
        Err(status) => {
            println!("ERROR: Cannot get size of allocated_vmo: {status}");
            return false;
        }
    };

    let size_bytes = std::cmp::min(
        vmo_size,
        buffer_collection_info.settings.buffer_settings.size_bytes as usize,
    );
    let mut bytes = vec![0xffu8; size_bytes];

    match allocated_vmo.read(&mut bytes, 0) {
        Ok(()) => {}
        Err(zx::Status::NOT_SUPPORTED) => {
            // If the allocated VMO is not readable, then we just skip value check,
            // since we do not expect it being cleared by write syscalls.
            println!("INFO: allocated_vmo doesn't support zx_vmo_read, skip value check");
            return true;
        }
        Err(_) => return false,
    }

    // Check if all the contents we read from the VMO are filled with zero.
    bytes.iter().all(|&b| b == 0)
}

#[cfg_attr(test, test)]
pub(crate) fn basic_allocation_succeeds_v1() {
    let _serial = serial_test_lock();
    assert!(run_basic_allocation_v1(|_| {}));
}

#[cfg_attr(test, test)]
pub(crate) fn zero_min_size_bytes_fails_v1() {
    let _serial = serial_test_lock();
    assert!(!run_basic_allocation_v1(|to_modify| {
        // Disable image_format_constraints so that the client is not specifying any min size
        // implied by image_format_constraints.
        to_modify.image_format_constraints_count = 0;
        // Also set 0 min_size_bytes, so that implied minimum overall size is 0.
        to_modify.buffer_memory_constraints.min_size_bytes = 0;
    }));
}

#[cfg_attr(test, test)]
pub(crate) fn zero_max_buffer_count_succeeds_only_for_now_v1() {
    let _serial = serial_test_lock();
    // With sysmem2 this will be expected to fail. With sysmem(1), this succeeds because 0 is
    // interpreted as replace with default.
    assert!(run_basic_allocation_v1(|to_modify| {
        to_modify.max_buffer_count = 0;
    }));
}

#[cfg_attr(test, test)]
pub(crate) fn zero_required_min_coded_width_succeeds_only_for_now_v1() {
    let _serial = serial_test_lock();
    // With sysmem2 this will be expected to fail. With sysmem(1), this succeeds because 0 is
    // interpreted as replace with default.
    assert!(run_basic_allocation_v1(|to_modify| {
        to_modify.image_format_constraints[0].required_min_coded_width = 0;
    }));
}

#[cfg_attr(test, test)]
pub(crate) fn zero_required_min_coded_height_succeeds_only_for_now_v1() {
    let _serial = serial_test_lock();
    // With sysmem2 this will be expected to fail. With sysmem(1), this succeeds because 0 is
    // interpreted as replace with default.
    assert!(run_basic_allocation_v1(|to_modify| {
        to_modify.image_format_constraints[0].required_min_coded_height = 0;
    }));
}

#[cfg_attr(test, test)]
pub(crate) fn zero_required_min_bytes_per_row_succeeds_only_for_now_v1() {
    let _serial = serial_test_lock();
    // With sysmem2 this will be expected to fail. With sysmem(1), this succeeds because 0 is
    // interpreted as replace with default.
    assert!(run_basic_allocation_v1(|to_modify| {
        to_modify.image_format_constraints[0].required_min_bytes_per_row = 0;
    }));
}

#[cfg_attr(test, test)]
pub(crate) fn duplicate_constraints_fails_v1() {
    let _serial = serial_test_lock();
    assert!(!run_basic_allocation_v1(|to_modify| {
        to_modify.image_format_constraints_count = 2;
        to_modify.image_format_constraints[1] = to_modify.image_format_constraints[0];
    }));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_before_allocate_success_v1() {
    let _serial = serial_test_lock();
    assert!(attach_token_succeeds_v1(
        AttachTiming::BeforeAllocation,
        |_| {},
        |_| {},
        |_| {},
        |_| {},
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_after_allocate_success_v1() {
    let _serial = serial_test_lock();
    assert!(attach_token_succeeds_v1(
        AttachTiming::AfterAllocation,
        |_| {},
        |_| {},
        |_| {},
        |_| {},
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_before_allocate_attached_failed_early_failure_v1() {
    let _serial = serial_test_lock();
    // Despite the attached token failing early, this still verifies that the non-attached tokens
    // are still ok and the LogicalBufferCollection is still ok.
    assert!(!attach_token_succeeds_v1(
        AttachTiming::BeforeAllocationFailEarly,
        |_| {},
        |_| {},
        |_| {},
        |_| {},
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_before_allocate_failure_buffer_sizes_v1() {
    let _serial = serial_test_lock();
    assert!(!attach_token_succeeds_v1(
        AttachTiming::BeforeAllocation,
        |_| {},
        |_| {},
        |to_modify| {
            to_modify.buffer_memory_constraints.max_size_bytes = (512 * 512) * 3 / 2 - 1;
        },
        |_| {},
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_after_allocate_failure_buffer_sizes_v1() {
    let _serial = serial_test_lock();
    assert!(!attach_token_succeeds_v1(
        AttachTiming::AfterAllocation,
        |_| {},
        |_| {},
        |to_modify| {
            to_modify.buffer_memory_constraints.max_size_bytes = (512 * 512) * 3 / 2 - 1;
        },
        |_| {},
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_before_allocate_success_buffer_counts_v1() {
    let _serial = serial_test_lock();
    const ATTACH_TOKEN_BUFFER_COUNT: u32 = 2;
    let buffers_needed = Cell::new(0u32);
    assert!(attach_token_succeeds_v1(
        AttachTiming::BeforeAllocation,
        |to_modify| {
            // 3
            buffers_needed.set(buffers_needed.get() + to_modify.min_buffer_count_for_camping);
        },
        |to_modify| {
            // 3
            buffers_needed.set(buffers_needed.get() + to_modify.min_buffer_count_for_camping);
            // 8
            to_modify.min_buffer_count = buffers_needed.get() + ATTACH_TOKEN_BUFFER_COUNT;
        },
        |to_modify| {
            // 2
            to_modify.min_buffer_count_for_camping = ATTACH_TOKEN_BUFFER_COUNT;
        },
        |_| {},
        8, // max(8, 3 + 3 + 2)
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_after_allocate_success_buffer_counts_v1() {
    let _serial = serial_test_lock();
    const ATTACH_TOKEN_BUFFER_COUNT: u32 = 2;
    let buffers_needed = Cell::new(0u32);
    assert!(attach_token_succeeds_v1(
        AttachTiming::AfterAllocation,
        |to_modify| {
            // 3
            buffers_needed.set(buffers_needed.get() + to_modify.min_buffer_count_for_camping);
        },
        |to_modify| {
            // 3
            buffers_needed.set(buffers_needed.get() + to_modify.min_buffer_count_for_camping);
            // 8
            to_modify.min_buffer_count = buffers_needed.get() + ATTACH_TOKEN_BUFFER_COUNT;
        },
        |to_modify| {
            // 2
            to_modify.min_buffer_count_for_camping = ATTACH_TOKEN_BUFFER_COUNT;
        },
        |_| {},
        8, // max(8, 3 + 3)
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_before_allocate_failure_buffer_counts_v1() {
    let _serial = serial_test_lock();
    assert!(!attach_token_succeeds_v1(
        AttachTiming::BeforeAllocation,
        |_| {},
        |_| {},
        |to_modify| {
            to_modify.min_buffer_count_for_camping = 1;
        },
        |_| {},
        // Only 6 get allocated, despite AttachToken() before allocation, because we intentionally
        // want AttachToken() before vs. after initial allocation to behave as close to the same as
        // possible.
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_after_allocate_failure_buffer_counts_v1() {
    let _serial = serial_test_lock();
    assert!(!attach_token_succeeds_v1(
        AttachTiming::AfterAllocation,
        |_| {},
        |_| {},
        |to_modify| {
            to_modify.min_buffer_count_for_camping = 1;
        },
        |_| {},
        // Only 6 get allocated at first, then AttachToken() sequence started after initial
        // allocation fails (it would have failed even if it had started before initial allocation
        // though).
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_selects_same_domain_as_initial_allocation_v1() {
    let _serial = serial_test_lock();
    // The first part is mostly to verify that we have a way of influencing an initial allocation
    // to pick RAM coherency domain, for the benefit of the second attach_token_succeeds_v1() call
    // below.
    assert!(attach_token_succeeds_v1(
        AttachTiming::AfterAllocation,
        |to_modify| {
            to_modify.buffer_memory_constraints.cpu_domain_supported = true;
            to_modify.buffer_memory_constraints.ram_domain_supported = true;
            to_modify.buffer_memory_constraints.inaccessible_domain_supported = false;
            // This will influence the initial allocation to pick RAM.
            to_modify.usage.display = fsysmem::DISPLAY_USAGE_LAYER;
            assert_ne!(to_modify.usage.cpu, 0);
        },
        |to_modify| {
            to_modify.buffer_memory_constraints.cpu_domain_supported = true;
            to_modify.buffer_memory_constraints.ram_domain_supported = true;
            to_modify.buffer_memory_constraints.inaccessible_domain_supported = false;
            assert_ne!(to_modify.usage.cpu, 0);
        },
        |to_modify| {
            to_modify.buffer_memory_constraints.cpu_domain_supported = true;
            to_modify.buffer_memory_constraints.ram_domain_supported = true;
            to_modify.buffer_memory_constraints.inaccessible_domain_supported = false;
            assert_ne!(to_modify.usage.cpu, 0);
        },
        |to_verify| {
            assert_eq!(
                fsysmem::CoherencyDomain::Ram,
                to_verify.settings.buffer_settings.coherency_domain
            );
        },
        6,
    ));
    // Now verify that if the initial allocation is CPU coherency domain, an attached token that
    // would normally prefer RAM domain can succeed but will get CPU because the initial allocation
    // already picked CPU.
    assert!(attach_token_succeeds_v1(
        AttachTiming::AfterAllocation,
        |to_modify| {
            to_modify.buffer_memory_constraints.cpu_domain_supported = true;
            to_modify.buffer_memory_constraints.ram_domain_supported = true;
            to_modify.buffer_memory_constraints.inaccessible_domain_supported = false;
            assert_ne!(to_modify.usage.cpu, 0);
        },
        |to_modify| {
            to_modify.buffer_memory_constraints.cpu_domain_supported = true;
            to_modify.buffer_memory_constraints.ram_domain_supported = true;
            to_modify.buffer_memory_constraints.inaccessible_domain_supported = false;
            assert_ne!(to_modify.usage.cpu, 0);
        },
        |to_modify| {
            to_modify.buffer_memory_constraints.cpu_domain_supported = true;
            to_modify.buffer_memory_constraints.ram_domain_supported = true;
            to_modify.buffer_memory_constraints.inaccessible_domain_supported = false;
            // This would normally influence to pick RAM coherency domain, but because the existing
            // BufferCollectionInfo says CPU, the attached participant will get CPU instead of its
            // normally-preferred RAM.
            to_modify.usage.display = fsysmem::DISPLAY_USAGE_LAYER;
            assert_ne!(to_modify.usage.cpu, 0);
        },
        |to_verify| {
            assert_eq!(
                fsysmem::CoherencyDomain::Cpu,
                to_verify.settings.buffer_settings.coherency_domain
            );
        },
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn set_dispensable_v1() {
    let _serial = serial_test_lock();
    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    enum Variant {
        DispensableFailureBeforeAllocation,
        DispensableFailureAfterAllocation,
    }
    let variants =
        [Variant::DispensableFailureBeforeAllocation, Variant::DispensableFailureAfterAllocation];
    for variant in variants {
        let allocator = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1");

        let (token_client_1, token_server_1) =
            create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
        let token_1 = TokenV1::new(token_client_1.into_channel());

        // Client 1 creates a token and new LogicalBufferCollection using
        // AllocateSharedCollection().
        allocator.allocate_shared_collection(token_server_1).expect("AllocateSharedCollection");

        let (token_client_2, token_server_2) =
            create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
        let token_2 = TokenV1::new(token_client_2.into_channel());

        // Client 1 duplicates its token and gives the duplicate to client 2 (this
        // test is single proc, so both clients are coming from this client
        // process - normally the two clients would be in separate processes with
        // token_client_2 transferred to another participant).
        token_1.duplicate(SAME_RIGHTS_U32, token_server_2).expect("token_1 Duplicate");

        // Client 1 calls SetDispensable() on token 2. Client 2's constraints will be part of the
        // initial allocation, but post-allocation, client 2 failure won't cause failure of the
        // LogicalBufferCollection.
        token_2.set_dispensable().expect("token_2 SetDispensable");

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

        // Client 2 connects to sysmem separately.
        let allocator_2 = connect_to_sysmem_service_v1().expect("connect_to_sysmem_service_v1 2");

        let (collection_client_2, collection_server_2) =
            create_endpoints::<fsysmem::BufferCollectionMarker>();
        let mut collection_2 = Some(CollectionV1::new(collection_client_2.into_channel()));

        // Just because we can, perform this sync as late as possible, just before
        // the BindSharedCollection() via allocator_2. Without this Sync(),
        // the BindSharedCollection() might arrive at the server before the
        // Duplicate() that delivered the server end of token_client_2 to sysmem,
        // which would cause sysmem to not recognize the token.
        collection_1.sync(INF).expect("collection_1 Sync");

        let token_2_client_end = ClientEnd::new(token_2.into_channel());
        assert!(!token_2_client_end.channel().is_invalid());
        allocator_2
            .bind_shared_collection(token_2_client_end, collection_server_2)
            .expect("BindSharedCollection 2");

        collection_1.set_constraints(true, &constraints_1).expect("collection_1 SetConstraints");

        if variant == Variant::DispensableFailureBeforeAllocation {
            // Client 2 will now abruptly close its channel. Since client 2 hasn't provided
            // constraints yet, the LogicalBufferCollection will fail.
            drop(collection_2.take());
        } else {
            // Client 2 SetConstraints().
            collection_2
                .as_ref()
                .unwrap()
                .set_constraints(true, &constraints_2)
                .expect("collection_2 SetConstraints");
        }

        // DispensableFailureAfterAllocation - The LogicalBufferCollection won't fail.
        let allocate_result_1 = collection_1.wait_for_buffers_allocated(INF);

        if variant == Variant::DispensableFailureBeforeAllocation {
            // The LogicalBufferCollection will be failed, because client 2 failed before providing
            // constraints.
            assert!(
                matches!(
                    allocate_result_1,
                    Err(fidl::Error::ClientChannelClosed { epitaph, .. })
                        if epitaph.is_peer_closed()
                ),
                "expected PEER_CLOSED, got {allocate_result_1:?}"
            );
            // next variant, if any
            continue;
        }
        debug_assert_eq!(variant, Variant::DispensableFailureAfterAllocation);

        // The LogicalBufferCollection will not be failed, because client 2 didn't fail before
        // allocation.
        let (status_1, buffer_collection_info_1) =
            allocate_result_1.expect("collection_1 WaitForBuffersAllocated");
        zx::Status::ok(status_1).expect("collection_1 WaitForBuffersAllocated status");
        // This being 4 instead of 2 proves that client 2's constraints were used.
        assert_eq!(buffer_collection_info_1.buffer_count, 4);

        // Now that we know allocation is done, client 2 will abruptly close its channel, which the
        // server treats as client 2 failure. Since client 2 has already provided constraints, this
        // won't fail the LogicalBufferCollection.
        drop(collection_2);

        // Give the LogicalBufferCollection time to fail if it were going to fail, which it isn't.
        nanosleep_duration(zx::MonotonicDuration::from_millis(250));

        // Verify LogicalBufferCollection still ok.
        collection_1.sync(INF).expect("collection_1 Sync");

        // next variant, if any
    }
}

#[cfg_attr(test, test)]
pub(crate) fn is_alternate_for_false_v1() {
    let _serial = serial_test_lock();
    let root_token = create_initial_token_v1();
    let token_a = create_token_under_token_v1(&root_token);
    let token_b = create_token_under_token_v1(&root_token);
    let token_b_node_ref = token_b.get_node_ref(INF).expect("token_b GetNodeRef");
    let is_alternate = token_a
        .is_alternate_for(token_b_node_ref, INF)
        .expect("token_a IsAlternateFor FIDL")
        .expect("token_a IsAlternateFor result");
    assert!(!is_alternate);
}

#[cfg_attr(test, test)]
pub(crate) fn is_alternate_for_true_v1() {
    let _serial = serial_test_lock();
    let root_token = create_initial_token_v1();
    let group = create_group_under_token_v1(&root_token);
    let token_a = create_token_under_group_v1(&group, SAME_RIGHTS_U32);
    let token_b = create_token_under_group_v1(&group, SAME_RIGHTS_U32);
    let token_b_node_ref = token_b.get_node_ref(INF).expect("token_b GetNodeRef");
    let is_alternate = token_a
        .is_alternate_for(token_b_node_ref, INF)
        .expect("token_a IsAlternateFor FIDL")
        .expect("token_a IsAlternateFor result");
    assert!(is_alternate);
}

#[cfg_attr(test, test)]
pub(crate) fn is_alternate_for_mini_stress_v1() {
    let _serial = serial_test_lock();
    let seed = rand::random::<u64>();

    // We use Rc<> in this test to make it easier to share code between
    // cases below.
    struct MiniStressState {
        prng: StdRng,
        tokens: Vec<Rc<TokenV1>>,
        groups: Vec<Rc<GroupV1>>,
    }

    impl MiniStressState {
        fn create_extra_group(&mut self, token: Rc<TokenV1>) -> Rc<TokenV1> {
            let group = Rc::new(create_group_under_token_v1(&token));
            self.groups.push(Rc::clone(&group));

            let child_0 = Rc::new(create_token_under_group_v1(&group, SAME_RIGHTS_U32));
            self.tokens.push(child_0);

            let child_1 = Rc::new(create_token_under_group_v1(&group, SAME_RIGHTS_U32));
            self.tokens.push(token);
            child_1
        }

        fn create_child_chain(
            &mut self,
            mut token: Rc<TokenV1>,
            additional_tokens: u32,
        ) -> Rc<TokenV1> {
            for i in 0..additional_tokens {
                if i == additional_tokens / 2 && self.prng.random::<u32>() % 2 == 0 {
                    token = self.create_extra_group(token);
                } else {
                    let child_token = Rc::new(create_token_under_token_v1(&token));
                    check_token_alive_v1(&child_token);
                    self.tokens.push(token);
                    token = child_token;
                }
            }
            token
        }
    }

    let mut state = MiniStressState {
        prng: StdRng::seed_from_u64(seed),
        tokens: Vec::new(),
        groups: Vec::new(),
    };

    const ITERATIONS: u32 = 50;
    for _ in 0..ITERATIONS {
        state.tokens.clear();
        state.groups.clear();
        let root_token = Rc::new(create_initial_token_v1());
        state.tokens.push(Rc::clone(&root_token));
        let branch_additional = state.prng.random::<u32>() % 5;
        let branch_token = state.create_child_chain(root_token, branch_additional);
        let is_alternate_for = state.prng.random::<u32>() % 2 != 0;
        let (child_a, child_b) = if is_alternate_for {
            let group = Rc::new(create_group_under_token_v1(&branch_token));
            state.groups.push(Rc::clone(&group));
            check_group_alive_v1(&group);
            // Both can remain direct children of group, or can become indirect children of group.
            let a = Rc::new(create_token_under_group_v1(&group, SAME_RIGHTS_U32));
            let b = Rc::new(create_token_under_group_v1(&group, SAME_RIGHTS_U32));
            (a, b)
        } else {
            // Both can remain branch_token, either can be parent of the other, or both can be
            // children (direct or indirect) of branch_token.
            (Rc::clone(&branch_token), Rc::clone(&branch_token))
        };
        let additional_a = state.prng.random::<u32>() % 5;
        let child_a = state.create_child_chain(child_a, additional_a);
        let additional_b = state.prng.random::<u32>() % 5;
        let child_b = state.create_child_chain(child_b, additional_b);
        let node_ref_b = child_b.get_node_ref(INF).expect("child_b GetNodeRef");
        let is_alternate = child_a
            .is_alternate_for(node_ref_b, INF)
            .expect("child_a IsAlternateFor FIDL")
            .expect("child_a IsAlternateFor result");
        assert_eq!(is_alternate_for, is_alternate);
    }
}

#[cfg(not(test))]
pub(crate) const BOOTFS_TESTS: &[sysmem_test_common::BootfsTest] = sysmem_test_common::bootfs_tests![
    heap_amlogic_secure_v1,
    heap_amlogic_secure_mini_stress_v1,
    heap_amlogic_secure_only_supports_inaccessible_v1,
    heap_amlogic_secure_vdec_v1,
    cpu_usage_and_inaccessible_domain_supported_succeeds_v1,
    allocated_buffer_zero_in_ram_v1,
    default_attributes_v1,
    too_many_formats_v1,
    too_many_buffers_v1,
    basic_allocation_succeeds_v1,
    zero_min_size_bytes_fails_v1,
    zero_max_buffer_count_succeeds_only_for_now_v1,
    zero_required_min_coded_width_succeeds_only_for_now_v1,
    zero_required_min_coded_height_succeeds_only_for_now_v1,
    zero_required_min_bytes_per_row_succeeds_only_for_now_v1,
    duplicate_constraints_fails_v1,
    attach_token_before_allocate_success_v1,
    attach_token_after_allocate_success_v1,
    attach_token_before_allocate_attached_failed_early_failure_v1,
    attach_token_before_allocate_failure_buffer_sizes_v1,
    attach_token_after_allocate_failure_buffer_sizes_v1,
    attach_token_before_allocate_success_buffer_counts_v1,
    attach_token_after_allocate_success_buffer_counts_v1,
    attach_token_before_allocate_failure_buffer_counts_v1,
    attach_token_after_allocate_failure_buffer_counts_v1,
    attach_token_selects_same_domain_as_initial_allocation_v1,
    set_dispensable_v1,
    is_alternate_for_false_v1,
    is_alternate_for_true_v1,
    is_alternate_for_mini_stress_v1,
];
