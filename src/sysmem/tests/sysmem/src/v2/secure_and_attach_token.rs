// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::helpers::{
    CollectionV2, GroupV2, INF, TokenV2, attach_token_succeeds_v2, check_group_alive_v2,
    check_token_alive_v2, connect_to_sysmem_service_v2, convert_token_to_collection_v2,
    create_group_under_token_v2, create_initial_token_v2, create_token_under_group_v2,
    create_token_under_token_v2, make_single_participant_collection_v2,
    set_default_collection_name_v2, verify_connectivity_v2,
};
use bind_fuchsia_amlogic_platform_sysmem_heap::{HEAP_TYPE_SECURE, HEAP_TYPE_SECURE_VDEC};
use fidl::endpoints::{ClientEnd, create_endpoints};
use fidl_fuchsia_images2 as fimages2;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_sysmem2 as fsysmem2;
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

fn verify_amlogic_secure_allocations_v2() {
    for _ in 0..64 {
        let collection =
            make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

        const BUFFER_COUNT: u32 = 4;
        const BUFFER_SIZE_BYTES: u64 = 64 * 1024;
        let constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                ..Default::default()
            }),
            min_buffer_count_for_camping: Some(BUFFER_COUNT),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(BUFFER_SIZE_BYTES),
                max_size_bytes: Some(128 * 1024),
                physically_contiguous_required: Some(true),
                secure_required: Some(true),
                ram_domain_supported: Some(false),
                cpu_domain_supported: Some(false),
                inaccessible_domain_supported: Some(true),
                permitted_heaps: Some(vec![sysmem_version::make_heap(HEAP_TYPE_SECURE, 0)]),
                ..Default::default()
            }),
            ..Default::default()
        };
        debug_assert!(constraints.image_format_constraints.is_none());

        collection
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            })
            .expect("SetConstraints");

        // This is the first round-trip to/from sysmem. A failure here can be due to any step above
        // failing async.
        let allocate_result = collection
            .wait_for_all_buffers_allocated(INF)
            .expect("WaitForAllBuffersAllocated FIDL")
            .expect("WaitForAllBuffersAllocated domain");
        let mut buffer_collection_info = allocate_result.buffer_collection_info.unwrap();
        let settings = buffer_collection_info.settings.as_ref().unwrap();
        let buffer_settings = settings.buffer_settings.as_ref().unwrap();
        let buffers = buffer_collection_info.buffers.as_ref().unwrap();
        assert_eq!(buffers.len(), BUFFER_COUNT as usize);
        assert_eq!(buffer_settings.size_bytes.unwrap(), BUFFER_SIZE_BYTES);
        assert!(buffer_settings.is_physically_contiguous.unwrap());
        assert!(buffer_settings.is_secure.unwrap());
        assert_eq!(
            buffer_settings.coherency_domain.unwrap(),
            fsysmem2::CoherencyDomain::Inaccessible
        );
        assert_eq!(
            buffer_settings.heap.as_ref().unwrap().heap_type.as_deref().unwrap(),
            HEAP_TYPE_SECURE
        );
        assert_eq!(buffer_settings.heap.as_ref().unwrap().id.unwrap(), 0);
        assert!(settings.image_format_constraints.is_none());

        for buffer in buffers {
            let vmo = buffer.vmo.as_ref().unwrap();
            assert!(!vmo.is_invalid());
            let size_bytes = vmo.get_size().expect("vmo get_size");
            assert_eq!(size_bytes, BUFFER_SIZE_BYTES);
        }

        let the_vmo = buffer_collection_info.buffers.as_mut().unwrap()[0].vmo.take().unwrap();
        let tester = SecureVmoReadTester::from_owned_vmo(the_vmo);
        tester.assert_cannot_read_secure();
    }
}

#[cfg_attr(test, test)]
pub(crate) fn heap_amlogic_secure_v2() {
    let _serial = serial_test_lock();
    if !is_board_with_amlogic_secure() {
        return;
    }

    verify_amlogic_secure_allocations_v2();
}

#[cfg_attr(test, test)]
pub(crate) fn heap_amlogic_secure_mini_stress_v2() {
    let _serial = serial_test_lock();
    if !is_board_with_amlogic_secure() {
        return;
    }

    // 256 64 KiB chunks, and well below protected_memory_size, even accounting for fragmentation.
    const BLOCK_SIZE: u32 = 64 * 1024;
    const TOTAL_SIZE_THRESHOLD: u32 = 256 * BLOCK_SIZE;
    // Buffers aren't required to be block aligned.
    const MAX_BUFFER_SIZE: u32 = 4 * BLOCK_SIZE;

    // For generating different sequences of random ranges, but still being able to easily repro any
    // failure by putting the u64 seed inside Some(...) here.
    const FORCED_SEED: Option<u64> = None;
    let seed: u64 = FORCED_SEED.unwrap_or_else(rand::random);

    struct VmoEntry {
        size: u32,
        vmo: zx::Vmo,
    }

    struct MiniStressState {
        prng: StdRng,
        total_size: u32,
        next_seq: u64,
        buffers: BTreeMap<(u32, u64), VmoEntry>,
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
                .or_else(|| self.buffers.first_key_value())
                .map(|(&k, _)| k)
        }

        fn add(&mut self) {
            let page_size = zx::system_get_page_size();
            let size = self.prng.random_range(1u32..=MAX_BUFFER_SIZE).next_multiple_of(page_size);
            self.total_size += size;

            let collection = make_single_participant_collection_v2()
                .expect("make_single_participant_collection_v2");
            const BUFFER_COUNT: u32 = 1;
            let constraints = fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                    ..Default::default()
                }),
                min_buffer_count_for_camping: Some(1),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(size as u64),
                    max_size_bytes: Some(size as u64),
                    physically_contiguous_required: Some(true),
                    secure_required: Some(true),
                    ram_domain_supported: Some(false),
                    cpu_domain_supported: Some(false),
                    inaccessible_domain_supported: Some(true),
                    permitted_heaps: Some(vec![sysmem_version::make_heap(HEAP_TYPE_SECURE, 0)]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            debug_assert!(constraints.image_format_constraints.is_none());

            collection
                .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints: Some(constraints),
                    ..Default::default()
                })
                .expect("SetConstraints");

            // This is the first round-trip to/from sysmem. A failure here can be due to any step
            // above failing async.
            let allocate_result = collection
                .wait_for_all_buffers_allocated(INF)
                .expect("WaitForAllBuffersAllocated FIDL")
                .expect("WaitForAllBuffersAllocated domain");
            let mut buffer_collection_info = allocate_result.buffer_collection_info.unwrap();
            let settings = buffer_collection_info.settings.as_ref().unwrap();
            let buffer_settings = settings.buffer_settings.as_ref().unwrap();
            let buffers = buffer_collection_info.buffers.as_ref().unwrap();
            assert_eq!(buffers.len(), BUFFER_COUNT as usize);
            assert_eq!(buffer_settings.size_bytes.unwrap(), size as u64);
            assert!(buffer_settings.is_physically_contiguous.unwrap());
            assert!(buffer_settings.is_secure.unwrap());
            assert_eq!(
                buffer_settings.coherency_domain.unwrap(),
                fsysmem2::CoherencyDomain::Inaccessible
            );
            assert_eq!(
                buffer_settings.heap.as_ref().unwrap().heap_type.as_deref().unwrap(),
                HEAP_TYPE_SECURE
            );
            assert_eq!(buffer_settings.heap.as_ref().unwrap().id.unwrap(), 0);
            assert!(settings.image_format_constraints.is_none());
            assert_eq!(buffers[0].vmo_usable_start.unwrap(), 0);

            let buffer = buffer_collection_info.buffers.as_mut().unwrap()[0].vmo.take().unwrap();
            let key: u32 = self.prng.random();
            let seq = self.next_seq;
            self.next_seq += 1;
            self.buffers.insert((key, seq), VmoEntry { size, vmo: buffer });
        }

        fn remove(&mut self) {
            let key = self.get_random_buffer_key().expect("buffers should not be empty");
            let entry = self.buffers.remove(&key).unwrap();
            self.total_size -= entry.size;
        }

        fn check_random_buffer_page(&mut self) {
            let key = self.get_random_buffer_key().expect("buffers should not be empty");
            let vmo = &self.buffers.get(&key).unwrap().vmo;
            let tester = SecureVmoReadTester::from_vmo_ref(vmo);
            tester.assert_cannot_read_secure();
        }
    }

    let mut state = MiniStressState {
        prng: StdRng::seed_from_u64(seed),
        total_size: 0,
        next_seq: 0,
        buffers: BTreeMap::new(),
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

    // Keep `state` alive across `verify_amlogic_secure_allocations_v2()` so the secure VMOs
    // remaining in `state.buffers` stay allocated during the post-stress allocation loop.
    verify_amlogic_secure_allocations_v2();
    drop(state);
}

#[cfg_attr(test, test)]
pub(crate) fn heap_amlogic_secure_only_supports_inaccessible_v2() {
    let _serial = serial_test_lock();
    if !is_board_with_amlogic_secure() {
        return;
    }

    let domains = [
        fsysmem2::CoherencyDomain::Cpu,
        fsysmem2::CoherencyDomain::Ram,
        fsysmem2::CoherencyDomain::Inaccessible,
    ];

    for is_id_unset in [false, true] {
        for domain in domains {
            let collection = make_single_participant_collection_v2()
                .expect("make_single_participant_collection_v2");

            const BUFFER_COUNT: u32 = 4;
            const BUFFER_SIZE_BYTES: u64 = 64 * 1024;
            let mut heap = sysmem_version::make_heap(HEAP_TYPE_SECURE, 0);
            if is_id_unset {
                // Intentionally leave id un-set for this singleton heap, to make sure id un-set
                // works.
                heap.id = None;
            }
            let constraints = fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                    ..Default::default()
                }),
                min_buffer_count_for_camping: Some(BUFFER_COUNT),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(BUFFER_SIZE_BYTES),
                    max_size_bytes: Some(128 * 1024),
                    physically_contiguous_required: Some(true),
                    secure_required: Some(true),
                    ram_domain_supported: Some(domain == fsysmem2::CoherencyDomain::Ram),
                    cpu_domain_supported: Some(domain == fsysmem2::CoherencyDomain::Cpu),
                    inaccessible_domain_supported: Some(
                        domain == fsysmem2::CoherencyDomain::Inaccessible,
                    ),
                    permitted_heaps: Some(vec![heap]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            debug_assert!(constraints.image_format_constraints.is_none());

            collection
                .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints: Some(constraints),
                    ..Default::default()
                })
                .expect("SetConstraints");

            let allocate_result = collection.wait_for_all_buffers_allocated(INF);

            if domain == fsysmem2::CoherencyDomain::Inaccessible {
                // This is the first round-trip to/from sysmem. A failure here can be due to any
                // step above failing async.
                let response = allocate_result
                    .expect("WaitForAllBuffersAllocated FIDL")
                    .expect("WaitForAllBuffersAllocated domain");
                let buffer_collection_info = response.buffer_collection_info.unwrap();
                let settings = buffer_collection_info.settings.as_ref().unwrap();
                let buffer_settings = settings.buffer_settings.as_ref().unwrap();

                assert_eq!(
                    buffer_collection_info.buffers.as_ref().unwrap().len(),
                    BUFFER_COUNT as usize
                );
                assert_eq!(buffer_settings.size_bytes.unwrap(), BUFFER_SIZE_BYTES);
                assert!(buffer_settings.is_physically_contiguous.unwrap());
                assert!(buffer_settings.is_secure.unwrap());
                assert_eq!(
                    buffer_settings.coherency_domain.unwrap(),
                    fsysmem2::CoherencyDomain::Inaccessible
                );
                assert_eq!(
                    buffer_settings.heap.as_ref().unwrap().heap_type.as_deref().unwrap(),
                    HEAP_TYPE_SECURE
                );
                assert_eq!(buffer_settings.heap.as_ref().unwrap().id.unwrap(), 0);
                assert!(settings.image_format_constraints.is_none());
            } else {
                assert!(
                    !matches!(allocate_result, Ok(Ok(_))),
                    "Sysmem should not allocate memory from secure heap with coherency domain {domain:?}"
                );
            }
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn heap_amlogic_secure_vdec_v2() {
    let _serial = serial_test_lock();
    if !is_board_with_amlogic_secure_vdec() {
        return;
    }

    for is_id_unset in [false, true] {
        let collection =
            make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

        const BUFFER_COUNT: u32 = 4;
        const BUFFER_SIZE_BYTES: u64 = 64 * 1024 - 1;
        let mut heap = sysmem_version::make_heap(HEAP_TYPE_SECURE_VDEC, 0);
        if is_id_unset {
            // Intentionally don't set id for this singleton heap to make sure un-set id works for
            // a singleton heap.
            heap.id = None;
        }
        let constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                video: Some(
                    fsysmem2::VIDEO_USAGE_DECRYPTOR_OUTPUT | fsysmem2::VIDEO_USAGE_HW_DECODER,
                ),
                ..Default::default()
            }),
            min_buffer_count_for_camping: Some(BUFFER_COUNT),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(BUFFER_SIZE_BYTES),
                max_size_bytes: Some(128 * 1024),
                physically_contiguous_required: Some(true),
                secure_required: Some(true),
                ram_domain_supported: Some(false),
                cpu_domain_supported: Some(false),
                inaccessible_domain_supported: Some(true),
                permitted_heaps: Some(vec![heap]),
                ..Default::default()
            }),
            ..Default::default()
        };
        debug_assert!(constraints.image_format_constraints.is_none());

        collection
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            })
            .expect("SetConstraints");

        // This is the first round-trip to/from sysmem. A failure here can be due to any step above
        // failing async.
        let allocate_result = collection
            .wait_for_all_buffers_allocated(INF)
            .expect("WaitForAllBuffersAllocated FIDL")
            .expect("WaitForAllBuffersAllocated domain");
        let mut buffer_collection_info = allocate_result.buffer_collection_info.unwrap();
        let settings = buffer_collection_info.settings.as_ref().unwrap();
        let buffer_settings = settings.buffer_settings.as_ref().unwrap();
        let buffers = buffer_collection_info.buffers.as_ref().unwrap();

        assert_eq!(buffers.len(), BUFFER_COUNT as usize);
        assert_eq!(buffer_settings.size_bytes.unwrap(), BUFFER_SIZE_BYTES);
        assert!(buffer_settings.is_physically_contiguous.unwrap());
        assert!(buffer_settings.is_secure.unwrap());
        assert_eq!(
            buffer_settings.coherency_domain.unwrap(),
            fsysmem2::CoherencyDomain::Inaccessible
        );
        assert_eq!(
            buffer_settings.heap.as_ref().unwrap().heap_type.as_deref().unwrap(),
            HEAP_TYPE_SECURE_VDEC
        );
        assert_eq!(buffer_settings.heap.as_ref().unwrap().id.unwrap(), 0);
        assert!(settings.image_format_constraints.is_none());

        let expected_size = BUFFER_SIZE_BYTES.next_multiple_of(zx::system_get_page_size() as u64);
        for buffer in buffers {
            let vmo = buffer.vmo.as_ref().unwrap();
            assert!(!vmo.is_invalid());
            let size_bytes = vmo.get_size().expect("vmo get_size");
            assert_eq!(size_bytes, expected_size);
        }

        let the_vmo = buffer_collection_info.buffers.as_mut().unwrap()[0].vmo.take().unwrap();
        let tester = SecureVmoReadTester::from_owned_vmo(the_vmo);
        tester.assert_cannot_read_secure();
    }
}

#[cfg_attr(test, test)]
pub(crate) fn non_overlapping_heap_lists_fails() {
    let _serial = serial_test_lock();
    if !is_board_with_amlogic_secure_vdec() {
        // In future we may want to add some test heaps just to be able to cover this case on any
        // HW, but for now we just return if we don't have two specific heaps with very similar
        // properties.
        return;
    }
    if !is_board_with_amlogic_secure() {
        // In future we may want to add some test heaps just to be able to cover this case on any
        // HW, but for now we just return if we don't have two specific heaps with very similar
        // properties.
        return;
    }

    for conflicting_heaps in 0..3u32 {
        let parent = create_initial_token_v2();
        let child = create_token_under_token_v2(&parent);

        let parent_collection = convert_token_to_collection_v2(parent);
        let child_collection = convert_token_to_collection_v2(child);

        // parent constraints
        {
            const BUFFER_SIZE_BYTES: u64 = 64 * 1024 - 1;
            let constraints = fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    video: Some(
                        fsysmem2::VIDEO_USAGE_DECRYPTOR_OUTPUT | fsysmem2::VIDEO_USAGE_HW_DECODER,
                    ),
                    ..Default::default()
                }),
                min_buffer_count_for_camping: Some(1),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(BUFFER_SIZE_BYTES),
                    max_size_bytes: Some(128 * 1024),
                    physically_contiguous_required: Some(true),
                    secure_required: Some(true),
                    ram_domain_supported: Some(false),
                    cpu_domain_supported: Some(false),
                    inaccessible_domain_supported: Some(true),
                    permitted_heaps: Some(vec![sysmem_version::make_heap(
                        HEAP_TYPE_SECURE_VDEC,
                        0,
                    )]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            debug_assert!(constraints.image_format_constraints.is_none());

            parent_collection
                .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints: Some(constraints),
                    ..Default::default()
                })
                .expect("parent SetConstraints");
        }

        // child constraints
        {
            const BUFFER_SIZE_BYTES: u64 = 64 * 1024 - 1;
            let heap = if conflicting_heaps == 0 {
                sysmem_version::make_heap(HEAP_TYPE_SECURE_VDEC, 0)
            } else {
                sysmem_version::make_heap(HEAP_TYPE_SECURE, 0)
            };
            let constraints = fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    video: Some(
                        fsysmem2::VIDEO_USAGE_DECRYPTOR_OUTPUT | fsysmem2::VIDEO_USAGE_HW_DECODER,
                    ),
                    ..Default::default()
                }),
                min_buffer_count_for_camping: Some(1),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(BUFFER_SIZE_BYTES),
                    max_size_bytes: Some(128 * 1024),
                    physically_contiguous_required: Some(true),
                    secure_required: Some(true),
                    ram_domain_supported: Some(false),
                    cpu_domain_supported: Some(false),
                    inaccessible_domain_supported: Some(true),
                    permitted_heaps: Some(vec![heap]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            debug_assert!(constraints.image_format_constraints.is_none());

            child_collection
                .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints: Some(constraints),
                    ..Default::default()
                })
                .expect("child SetConstraints");
        }

        let parent_allocate_result = parent_collection.wait_for_all_buffers_allocated(INF);

        if conflicting_heaps == 0 {
            let response = parent_allocate_result
                .expect("parent WaitForAllBuffersAllocated FIDL")
                .expect("parent WaitForAllBuffersAllocated domain");
            assert_eq!(
                response
                    .buffer_collection_info
                    .unwrap()
                    .settings
                    .unwrap()
                    .buffer_settings
                    .unwrap()
                    .heap
                    .unwrap(),
                sysmem_version::make_heap(HEAP_TYPE_SECURE_VDEC, 0)
            );
        } else {
            assert_ne!(conflicting_heaps, 0);
            assert!(!matches!(parent_allocate_result, Ok(Ok(_))));
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn cpu_usage_and_inaccessible_domain_supported_succeeds_v2() {
    let _serial = serial_test_lock();
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    const BUFFER_COUNT: u32 = 3;
    const BUFFER_SIZE: u64 = 64 * 1024;
    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(BUFFER_COUNT),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(BUFFER_SIZE),
            max_size_bytes: Some(128 * 1024),
            physically_contiguous_required: Some(false),
            secure_required: Some(false),
            ram_domain_supported: Some(false),
            cpu_domain_supported: Some(true),
            inaccessible_domain_supported: Some(true),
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

    // This is the first round-trip to/from sysmem. A failure here can be due to any step above
    // failing async.
    let allocate_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");
    let buffer_collection_info = allocate_result.buffer_collection_info.unwrap();
    let settings = buffer_collection_info.settings.as_ref().unwrap();
    let buffer_settings = settings.buffer_settings.as_ref().unwrap();
    let buffers = buffer_collection_info.buffers.as_ref().unwrap();

    assert_eq!(buffers.len(), BUFFER_COUNT as usize);
    assert_eq!(buffer_settings.size_bytes.unwrap(), BUFFER_SIZE);
    assert!(!buffer_settings.is_physically_contiguous.unwrap());
    assert!(!buffer_settings.is_secure.unwrap());
    assert_eq!(buffer_settings.coherency_domain.unwrap(), fsysmem2::CoherencyDomain::Cpu);
    assert!(settings.image_format_constraints.is_none());

    for buffer in buffers {
        let vmo = buffer.vmo.as_ref().unwrap();
        assert!(!vmo.is_invalid());
        let size_bytes = vmo.get_size().expect("vmo get_size");
        assert_eq!(size_bytes, BUFFER_SIZE);
    }
}

#[cfg_attr(test, test)]
pub(crate) fn allocated_buffer_zero_in_ram_v2() {
    let _serial = serial_test_lock();
    const BUFFER_COUNT: u32 = 1;
    // Since we're reading from buffer start to buffer end, let's not allocate too large a buffer,
    // since perhaps that'd hide problems if the cache flush is missing in sysmem.
    const BUFFER_SIZE: usize = 64 * 1024;
    const ITERATION_COUNT: u32 = 200;

    let zero_buffer = vec![0u8; BUFFER_SIZE];
    let mut tmp_buffer = vec![0u8; BUFFER_SIZE];
    for _ in 0..ITERATION_COUNT {
        let collection =
            make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

        let constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
                ..Default::default()
            }),
            min_buffer_count_for_camping: Some(BUFFER_COUNT),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(BUFFER_SIZE as u64),
                max_size_bytes: Some(BUFFER_SIZE as u64),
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

        // This is the first round-trip to/from sysmem. A failure here can be due to any step above
        // failing async.
        let allocate_result = collection
            .wait_for_all_buffers_allocated(INF)
            .expect("WaitForAllBuffersAllocated FIDL")
            .expect("WaitForAllBuffersAllocated domain");

        // We intentionally don't check a bunch of stuff here. We assume that sysmem allocated
        // BUFFER_COUNT (1) buffer of BUFFER_SIZE (64 KiB). That way we're comparing ASAP after
        // buffer allocation, in case that helps catch any failure to actually zero in RAM. Ideally
        // we'd read using a DMA in this test instead of using CPU reads, but that wouldn't be a
        // portable test.
        let mut buffer_collection_info = allocate_result.buffer_collection_info.unwrap();
        let vmo = buffer_collection_info.buffers.as_mut().unwrap()[0].vmo.take().unwrap();

        // Before we read from the VMO, we need to invalidate cache for the VMO. We do this via a
        // syscall since it seems like mapping would have a greater chance of doing a fence.
        // Unfortunately none of these steps are guaranteed not to hide a problem with flushing or
        // fence in sysmem...
        vmo.op_range(zx::VmoOp::CACHE_INVALIDATE, 0, BUFFER_SIZE as u64)
            .expect("vmo op_range CACHE_INVALIDATE");

        // Read using a syscall instead of mapping, just in case mapping would do a bigger fence.
        vmo.read(&mut tmp_buffer, 0).expect("vmo read");

        // Any non-zero bytes could be a problem with sysmem's zeroing, or cache flushing, or
        // fencing of the flush (depending on whether a given architecture is willing to cancel a
        // cache line flush on later cache line invalidate, which would seem at least somewhat
        // questionable, and may not be a thing). This not catching a problem doesn't mean there
        // are no problems, so that's why we loop ITERATION_COUNT times to see if we can detect a
        // problem.
        assert!(tmp_buffer == zero_buffer, "allocated buffer contained non-zero bytes");

        // These should be noticed by sysmem before we've allocated enough space in the loop to
        // cause any trouble allocating:
        // drop(vmo)
        // drop(collection)
    }
}

// Test that most image format constraints don't need to be specified.
#[cfg_attr(test, test)]
pub(crate) fn default_attributes_v2() {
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

    // This is the first round-trip to/from sysmem. A failure here can be due to any step above
    // failing async.
    let allocate_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");
    let buffer_collection_info = allocate_result.buffer_collection_info.unwrap();

    let vmo_size = buffer_collection_info.buffers.as_ref().unwrap()[0]
        .vmo
        .as_ref()
        .unwrap()
        .get_size()
        .expect("vmo get_size");

    // The buffer must be able to hold an image that's at least 512x1024 NV12, due to the required
    // max sizes above.
    assert!(
        512 * 1024 * 3 / 2
            <= buffer_collection_info
                .settings
                .as_ref()
                .unwrap()
                .buffer_settings
                .as_ref()
                .unwrap()
                .size_bytes
                .unwrap()
    );
    assert!(512 * 1024 * 3 / 2 <= vmo_size);
}

// Check that the sending FIDL code validates how many image format constraints there are.
#[cfg_attr(test, test)]
pub(crate) fn too_many_formats_v2() {
    let _serial = serial_test_lock();
    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");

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

    let max_formats =
        fsysmem2::MAX_COUNT_BUFFER_COLLECTION_CONSTRAINTS_IMAGE_FORMAT_CONSTRAINTS as usize;
    let image_format_constraints = vec![
        fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::Nv12),
            color_spaces: Some(vec![fimages2::ColorSpace::Rec709]),
            required_max_size: Some(fmath::SizeU { width: 512, height: 1024 }),
            ..Default::default()
        };
        max_formats + 1
    ];

    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(1),
            ..Default::default()
        }),
        image_format_constraints: Some(image_format_constraints),
        ..Default::default()
    };

    // The FIDL sending code will immediately notice there are too many image_format_constraints,
    // before the server ever sees the message.
    assert!(
        collection
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            })
            .is_err()
    );

    // Verify that the server didn't crash, and that the server never saw the above SetConstraints().
    // The FIDL sending code didn't close the channel during the above SetConstraints().
    collection.sync(INF).expect("collection Sync");
}

// Check that the server checks for min_buffer_count too large.
#[cfg_attr(test, test)]
pub(crate) fn too_many_buffers_v2() {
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

    let min_size_bytes = zx::system_get_page_size() as u64;
    let constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ),
            ..Default::default()
        }),
        min_buffer_count: Some((1024 * 1024 * 1024 / min_size_bytes) as u32),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(min_size_bytes),
            cpu_domain_supported: Some(true),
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

    let allocation_result = collection.wait_for_all_buffers_allocated(INF);
    assert!(!matches!(allocation_result, Ok(Ok(_))));

    verify_connectivity_v2(&allocator).expect("verify_connectivity_v2");
}

fn run_basic_allocation_v2(
    modify_constraints: impl FnOnce(&mut fsysmem2::BufferCollectionConstraints),
) -> bool {
    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");

    let mut constraints = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(3),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            // This min_size_bytes is intentionally too small to hold the min_size width and height
            // in NV12 format.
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

    modify_constraints(&mut constraints);

    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("SetConstraints");

    // This is the first round-trip to/from sysmem. A failure here can be due to any step above
    // failing async.
    let allocate_result = match collection.wait_for_all_buffers_allocated(INF) {
        Ok(Ok(response)) => response,
        Ok(Err(err)) => {
            println!("WaitForAllBuffersAllocated failed - domain status: {err:?}");
            return false;
        }
        Err(err) => {
            println!("WaitForAllBuffersAllocated failed - framework error: {err:?}");
            return false;
        }
    };

    // Check if the contents in allocated VMOs are already filled with zero.
    // If the allocated VMO is readable, then we would expect it could be cleared by sysmem;
    // otherwise we just skip this check.
    let mut buffer_collection_info = allocate_result.buffer_collection_info.unwrap();

    let allocated_vmo = buffer_collection_info.buffers.as_mut().unwrap()[0].vmo.take().unwrap();
    let vmo_size = match allocated_vmo.get_size() {
        Ok(size) => size as usize,
        Err(status) => {
            println!("ERROR: Cannot get size of allocated_vmo: {status}");
            return false;
        }
    };

    let size_bytes = std::cmp::min(
        vmo_size,
        buffer_collection_info
            .settings
            .as_ref()
            .unwrap()
            .buffer_settings
            .as_ref()
            .unwrap()
            .size_bytes
            .unwrap() as usize,
    );
    let mut bytes = vec![0xffu8; size_bytes];

    match allocated_vmo.read(&mut bytes, 0) {
        Err(zx::Status::NOT_SUPPORTED) => {
            // If the allocated VMO is not readable, then we just skip value check,
            // since we do not expect it being cleared by write syscalls.
            println!("INFO: allocated_vmo doesn't support zx_vmo_read, skip value check");
            return true;
        }
        Ok(()) => {}
        Err(status) => {
            println!("ERROR: allocated_vmo.read failed: {status}");
            return false;
        }
    }

    // Check if all the contents we read from the VMO are filled with zero.
    bytes.iter().all(|&b| b == 0)
}

#[cfg_attr(test, test)]
pub(crate) fn basic_allocation_succeeds_v2() {
    let _serial = serial_test_lock();
    assert!(run_basic_allocation_v2(|_| {}));
}

#[cfg_attr(test, test)]
pub(crate) fn zero_min_size_bytes_fails_v2() {
    let _serial = serial_test_lock();
    assert!(!run_basic_allocation_v2(|to_modify| {
        // Disable image_format_constraints so that the client is not specifying any min size via
        // implied by image_format_constraints.
        to_modify.image_format_constraints.as_mut().unwrap().clear();
        // Also set 0 min_size_bytes, so that implied minimum overall size is 0.
        to_modify.buffer_memory_constraints.as_mut().unwrap().min_size_bytes = Some(0);
    }));
}

#[cfg_attr(test, test)]
pub(crate) fn zero_max_buffer_count_fails_in_v2() {
    let _serial = serial_test_lock();
    // With sysmem2 this will be expected to fail. With sysmem(1), this succeeds because 0 is
    // interpreted as replace with default.
    assert!(!run_basic_allocation_v2(|to_modify| {
        to_modify.max_buffer_count = Some(0);
    }));
}

#[cfg_attr(test, test)]
pub(crate) fn zero_required_min_coded_width_fails_in_v2() {
    let _serial = serial_test_lock();
    // With sysmem2 this will be expected to fail. With sysmem(1), this succeeds because 0 is
    // interpreted as replace with default.
    assert!(!run_basic_allocation_v2(|to_modify| {
        let ifc = &mut to_modify.image_format_constraints.as_mut().unwrap()[0];
        let req_min = ifc.required_min_size.get_or_insert_with(|| {
            // not testing height 0, so set height to 1
            fmath::SizeU { width: 0, height: 1 }
        });
        req_min.width = 0;
    }));
}

#[cfg_attr(test, test)]
pub(crate) fn zero_required_min_coded_height_fails_in_v2() {
    let _serial = serial_test_lock();
    // With sysmem2 this will be expected to fail. With sysmem(1), this succeeds because 0 is
    // interpreted as replace with default.
    assert!(!run_basic_allocation_v2(|to_modify| {
        let ifc = &mut to_modify.image_format_constraints.as_mut().unwrap()[0];
        let req_min = ifc.required_min_size.get_or_insert_with(|| {
            // not testing width 0, so set width to 1
            fmath::SizeU { width: 1, height: 0 }
        });
        req_min.height = 0;
    }));
}

#[cfg_attr(test, test)]
pub(crate) fn duplicate_constraints_fails_v2() {
    let _serial = serial_test_lock();
    assert!(!run_basic_allocation_v2(|to_modify| {
        let ifcs = to_modify.image_format_constraints.as_mut().unwrap();
        let dup = ifcs[0].clone();
        ifcs.push(dup);
    }));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_before_allocate_success_v2() {
    let _serial = serial_test_lock();
    assert!(attach_token_succeeds_v2(
        AttachTiming::BeforeAllocation,
        |_| {},
        |_| {},
        |_| {},
        |_| {},
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_after_allocate_success_v2() {
    let _serial = serial_test_lock();
    assert!(attach_token_succeeds_v2(
        AttachTiming::AfterAllocation,
        |_| {},
        |_| {},
        |_| {},
        |_| {},
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_before_allocate_attached_failed_early_failure_v2() {
    let _serial = serial_test_lock();
    // Despite the attached token failing early, this still verifies that the non-attached tokens
    // are still ok and the LogicalBufferCollection is still ok.
    assert!(!attach_token_succeeds_v2(
        AttachTiming::BeforeAllocationFailEarly,
        |_| {},
        |_| {},
        |_| {},
        |_| {},
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_before_allocate_failure_buffer_sizes_v2() {
    let _serial = serial_test_lock();
    assert!(!attach_token_succeeds_v2(
        AttachTiming::BeforeAllocation,
        |_| {},
        |_| {},
        |to_modify| {
            to_modify.buffer_memory_constraints.as_mut().unwrap().max_size_bytes =
                Some((512 * 512) * 3 / 2 - 1);
        },
        |_| {},
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_after_allocate_failure_buffer_sizes_v2() {
    let _serial = serial_test_lock();
    assert!(!attach_token_succeeds_v2(
        AttachTiming::AfterAllocation,
        |_| {},
        |_| {},
        |to_modify| {
            to_modify.buffer_memory_constraints.as_mut().unwrap().max_size_bytes =
                Some((512 * 512) * 3 / 2 - 1);
        },
        |_| {},
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_before_allocate_success_buffer_counts_v2() {
    let _serial = serial_test_lock();
    const ATTACH_TOKEN_BUFFER_COUNT: u32 = 2;
    let buffers_needed = Cell::new(0u32);
    assert!(attach_token_succeeds_v2(
        AttachTiming::BeforeAllocation,
        |to_modify| {
            // 3
            buffers_needed
                .set(buffers_needed.get() + to_modify.min_buffer_count_for_camping.unwrap());
        },
        |to_modify| {
            // 3
            let total = buffers_needed.get() + to_modify.min_buffer_count_for_camping.unwrap();
            buffers_needed.set(total);
            // 8
            to_modify.min_buffer_count = Some(total + ATTACH_TOKEN_BUFFER_COUNT);
        },
        |to_modify| {
            // 2
            to_modify.min_buffer_count_for_camping = Some(ATTACH_TOKEN_BUFFER_COUNT);
        },
        |_| {},
        8, // max(8, 3 + 3 + 2)
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_after_allocate_success_buffer_counts_v2() {
    let _serial = serial_test_lock();
    const ATTACH_TOKEN_BUFFER_COUNT: u32 = 2;
    let buffers_needed = Cell::new(0u32);
    assert!(attach_token_succeeds_v2(
        AttachTiming::AfterAllocation,
        |to_modify| {
            // 3
            buffers_needed
                .set(buffers_needed.get() + to_modify.min_buffer_count_for_camping.unwrap());
        },
        |to_modify| {
            // 3
            let total = buffers_needed.get() + to_modify.min_buffer_count_for_camping.unwrap();
            buffers_needed.set(total);
            // 8
            to_modify.min_buffer_count = Some(total + ATTACH_TOKEN_BUFFER_COUNT);
        },
        |to_modify| {
            // 2
            to_modify.min_buffer_count_for_camping = Some(ATTACH_TOKEN_BUFFER_COUNT);
        },
        |_| {},
        8, // max(8, 3 + 3)
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_before_allocate_failure_buffer_counts_v2() {
    let _serial = serial_test_lock();
    assert!(!attach_token_succeeds_v2(
        AttachTiming::BeforeAllocation,
        |_| {},
        |_| {},
        |to_modify| {
            to_modify.min_buffer_count_for_camping = Some(1);
        },
        |_| {},
        // Only 6 get allocated, despite AttachToken() before allocation, because we intentionally
        // want AttachToken() before vs. after initial allocation to behave as close to the same as
        // possible.
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_after_allocate_failure_buffer_counts_v2() {
    let _serial = serial_test_lock();
    assert!(!attach_token_succeeds_v2(
        AttachTiming::AfterAllocation,
        |_| {},
        |_| {},
        |to_modify| {
            to_modify.min_buffer_count_for_camping = Some(1);
        },
        |_| {},
        // Only 6 get allocated at first, then AttachToken() sequence started after initial
        // allocation fails (it would have failed even if it had started before initial allocation
        // though).
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn attach_token_selects_same_domain_as_initial_allocation_v2() {
    let _serial = serial_test_lock();
    // The first part is mostly to verify that we have a way of influencing an initial allocation
    // to pick RAM coherency domain, for the benefit of the second attach_token_succeeds_v2() call
    // below.
    assert!(attach_token_succeeds_v2(
        AttachTiming::AfterAllocation,
        |to_modify| {
            let bmc = to_modify.buffer_memory_constraints.as_mut().unwrap();
            bmc.cpu_domain_supported = Some(true);
            bmc.ram_domain_supported = Some(true);
            bmc.inaccessible_domain_supported = Some(false);
            // This will influence the initial allocation to pick RAM.
            let usage = to_modify.usage.as_mut().unwrap();
            usage.display = Some(fsysmem2::DISPLAY_USAGE_LAYER);
            assert_ne!(usage.cpu.unwrap(), 0);
        },
        |to_modify| {
            let bmc = to_modify.buffer_memory_constraints.as_mut().unwrap();
            bmc.cpu_domain_supported = Some(true);
            bmc.ram_domain_supported = Some(true);
            bmc.inaccessible_domain_supported = Some(false);
            assert_ne!(to_modify.usage.as_ref().unwrap().cpu.unwrap(), 0);
        },
        |to_modify| {
            let bmc = to_modify.buffer_memory_constraints.as_mut().unwrap();
            bmc.cpu_domain_supported = Some(true);
            bmc.ram_domain_supported = Some(true);
            bmc.inaccessible_domain_supported = Some(false);
            assert_ne!(to_modify.usage.as_ref().unwrap().cpu.unwrap(), 0);
        },
        |to_verify| {
            assert_eq!(
                fsysmem2::CoherencyDomain::Ram,
                to_verify
                    .settings
                    .as_ref()
                    .unwrap()
                    .buffer_settings
                    .as_ref()
                    .unwrap()
                    .coherency_domain
                    .unwrap()
            );
        },
        6,
    ));

    // Now verify that if the initial allocation is CPU coherency domain, an attached token that
    // would normally prefer RAM domain can succeed but will get CPU because the initial allocation
    // already picked CPU.
    assert!(attach_token_succeeds_v2(
        AttachTiming::AfterAllocation,
        |to_modify| {
            let bmc = to_modify.buffer_memory_constraints.as_mut().unwrap();
            bmc.cpu_domain_supported = Some(true);
            bmc.ram_domain_supported = Some(true);
            bmc.inaccessible_domain_supported = Some(false);
            assert_ne!(to_modify.usage.as_ref().unwrap().cpu.unwrap(), 0);
        },
        |to_modify| {
            let bmc = to_modify.buffer_memory_constraints.as_mut().unwrap();
            bmc.cpu_domain_supported = Some(true);
            bmc.ram_domain_supported = Some(true);
            bmc.inaccessible_domain_supported = Some(false);
            assert_ne!(to_modify.usage.as_ref().unwrap().cpu.unwrap(), 0);
        },
        |to_modify| {
            let bmc = to_modify.buffer_memory_constraints.as_mut().unwrap();
            bmc.cpu_domain_supported = Some(true);
            bmc.ram_domain_supported = Some(true);
            bmc.inaccessible_domain_supported = Some(false);
            // This would normally influence to pick RAM coherency domain, but because the existing
            // BufferCollectionInfo says CPU, the attached participant will get CPU instead of its
            // normally-preferred RAM.
            let usage = to_modify.usage.as_mut().unwrap();
            usage.display = Some(fsysmem2::DISPLAY_USAGE_LAYER);
            assert_ne!(usage.cpu.unwrap(), 0);
        },
        |to_verify| {
            assert_eq!(
                fsysmem2::CoherencyDomain::Cpu,
                to_verify
                    .settings
                    .as_ref()
                    .unwrap()
                    .buffer_settings
                    .as_ref()
                    .unwrap()
                    .coherency_domain
                    .unwrap()
            );
        },
        6,
    ));
}

#[cfg_attr(test, test)]
pub(crate) fn set_dispensable_v2() {
    let _serial = serial_test_lock();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Variant {
        DispensableFailureBeforeAllocation,
        DispensableFailureAfterAllocation,
    }
    let variants =
        [Variant::DispensableFailureBeforeAllocation, Variant::DispensableFailureAfterAllocation];

    for variant in variants {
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
        let token_2 = TokenV2::new(token_client_2.into_channel());

        // Client 1 duplicates its token and gives the duplicate to client 2 (this test is single
        // proc, so both clients are coming from this client process - normally the two clients
        // would be in separate processes with token_client_2 transferred to another participant).
        token_1
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(token_server_2),
                ..Default::default()
            })
            .expect("token_1 Duplicate");

        // Client 1 calls SetDispensable() on token 2. Client 2's constraints will be part of the
        // initial allocation, but post-allocation, client 2 failure won't cause failure of the
        // LogicalBufferCollection.
        token_2.set_dispensable().expect("token_2 SetDispensable");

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

        // constraints_2 is just a clone of constraints_1 - since both participants specify
        // min_buffer_count_for_camping 2, the total number of allocated buffers will be 4.
        let constraints_2 = constraints_1.clone();
        assert_eq!(constraints_2.min_buffer_count_for_camping, Some(2));

        // Client 2 connects to sysmem separately.
        let allocator_2 = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2 2");

        let (collection_client_2, collection_server_2) =
            create_endpoints::<fsysmem2::BufferCollectionMarker>();
        let mut collection_2 = Some(CollectionV2::new(collection_client_2.into_channel()));

        // Just because we can, perform this sync as late as possible, just before the
        // BindSharedCollection() via allocator_2. Without this Sync(), the BindSharedCollection()
        // might arrive at the server before the Duplicate() that delivered the server end of
        // token_client_2 to sysmem, which would cause sysmem to not recognize the token.
        collection_1.sync(INF).expect("collection_1 Sync");

        let token_2_client_end = ClientEnd::new(token_2.into_channel());
        assert!(!token_2_client_end.channel().is_invalid());

        allocator_2
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(token_2_client_end),
                buffer_collection_request: Some(collection_server_2),
                ..Default::default()
            })
            .expect("BindSharedCollection 2");

        collection_1
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints_1),
                ..Default::default()
            })
            .expect("collection_1 SetConstraints");

        if variant == Variant::DispensableFailureBeforeAllocation {
            // Client 2 will now abruptly close its channel. Since client 2 hasn't provided
            // constraints yet, the LogicalBufferCollection will fail.
            drop(collection_2.take());
        } else {
            // Client 2 SetConstraints().
            collection_2
                .as_ref()
                .unwrap()
                .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints: Some(constraints_2),
                    ..Default::default()
                })
                .expect("collection_2 SetConstraints");
        }

        // DispensableFailureAfterAllocation - The LogicalBufferCollection won't fail.
        let allocate_result_1 = collection_1.wait_for_all_buffers_allocated(INF);

        if variant == Variant::DispensableFailureBeforeAllocation {
            // The LogicalBufferCollection will be failed, because client 2 failed before providing
            // constraints.
            assert!(
                matches!(
                    allocate_result_1,
                    Err(fidl::Error::ClientChannelClosed { epitaph, .. })
                        if epitaph.is_peer_closed()
                ),
                "expected peer closed framework error, got {allocate_result_1:?}"
            );
            // next variant, if any
            continue;
        }
        debug_assert!(variant == Variant::DispensableFailureAfterAllocation);

        // The LogicalBufferCollection will not be failed, because client 2 didn't fail before
        // allocation.
        let allocate_response_1 = allocate_result_1
            .expect("collection_1 WaitForAllBuffersAllocated FIDL")
            .expect("collection_1 WaitForAllBuffersAllocated domain");
        // This being 4 instead of 2 proves that client 2's constraints were used.
        assert_eq!(allocate_response_1.buffer_collection_info.unwrap().buffers.unwrap().len(), 4);

        // Now that we know allocation is done, client 2 will abruptly close its channel, which the
        // server treats as client 2 failure. Since client 2 has already provided constraints, this
        // won't fail the LogicalBufferCollection.
        drop(collection_2);

        // Give the LogicalBufferCollection time to fail if it were going to fail, which it isn't.
        nanosleep_duration(zx::MonotonicDuration::from_millis(250));

        // Verify LogicalBufferCollection still ok.
        collection_1.sync(INF).expect("collection_1 Sync");
    }
}

#[cfg_attr(test, test)]
pub(crate) fn is_alternate_for_false_v2() {
    let _serial = serial_test_lock();
    let root_token = create_initial_token_v2();
    let token_a = create_token_under_token_v2(&root_token);
    let token_b = create_token_under_token_v2(&root_token);
    let response = token_b.get_node_ref(INF).expect("token_b GetNodeRef");
    let token_b_node_ref = response.node_ref.unwrap();
    let result = token_a
        .is_alternate_for(
            fsysmem2::NodeIsAlternateForRequest {
                node_ref: Some(token_b_node_ref),
                ..Default::default()
            },
            INF,
        )
        .expect("token_a IsAlternateFor FIDL")
        .expect("token_a IsAlternateFor domain");
    assert!(!result.is_alternate.unwrap());
}

#[cfg_attr(test, test)]
pub(crate) fn is_alternate_for_true_v2() {
    let _serial = serial_test_lock();
    let root_token = create_initial_token_v2();
    let group = create_group_under_token_v2(&root_token);
    let token_a = create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS);
    let token_b = create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS);
    let response = token_b.get_node_ref(INF).expect("token_b GetNodeRef");
    let token_b_node_ref = response.node_ref.unwrap();
    let result = token_a
        .is_alternate_for(
            fsysmem2::NodeIsAlternateForRequest {
                node_ref: Some(token_b_node_ref),
                ..Default::default()
            },
            INF,
        )
        .expect("token_a IsAlternateFor FIDL")
        .expect("token_a IsAlternateFor domain");
    assert!(result.is_alternate.unwrap());
}

#[cfg_attr(test, test)]
pub(crate) fn is_alternate_for_mini_stress_v2() {
    let _serial = serial_test_lock();
    let seed: u64 = rand::random();

    // We use Rc<> in this test to make it easier to share code between cases below.
    struct MiniStressState {
        prng: StdRng,
        tokens: Vec<Rc<TokenV2>>,
        groups: Vec<Rc<GroupV2>>,
    }

    impl MiniStressState {
        fn create_extra_group(&mut self, token: Rc<TokenV2>) -> Rc<TokenV2> {
            let group = Rc::new(create_group_under_token_v2(&token));
            self.groups.push(Rc::clone(&group));

            let child_0 = Rc::new(create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS));
            self.tokens.push(child_0);

            let child_1 = Rc::new(create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS));
            self.tokens.push(token);
            child_1
        }

        fn create_child_chain(
            &mut self,
            mut token: Rc<TokenV2>,
            additional_tokens: u32,
        ) -> Rc<TokenV2> {
            for i in 0..additional_tokens {
                if i == additional_tokens / 2 && self.prng.random::<u32>() % 2 == 0 {
                    token = self.create_extra_group(token);
                } else {
                    let child_token = Rc::new(create_token_under_token_v2(&token));
                    check_token_alive_v2(&child_token);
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
        let root_token = Rc::new(create_initial_token_v2());
        state.tokens.push(Rc::clone(&root_token));
        let branch_len = state.prng.random::<u32>() % 5;
        let branch_token = state.create_child_chain(root_token, branch_len);
        let is_alternate_for = (state.prng.random::<u32>() % 2) != 0;
        let (child_a, child_b) = if is_alternate_for {
            let group = Rc::new(create_group_under_token_v2(&branch_token));
            state.groups.push(Rc::clone(&group));
            check_group_alive_v2(&group);
            // Both can remain direct children of group, or can become indirect children of group.
            (
                Rc::new(create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS)),
                Rc::new(create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS)),
            )
        } else {
            // Both can remain branch_token, either can be parent of the other, or both can be
            // children (direct or indirect) of branch_token.
            (Rc::clone(&branch_token), Rc::clone(&branch_token))
        };
        state.tokens.push(branch_token);

        let chain_len_a = state.prng.random::<u32>() % 5;
        let child_a = state.create_child_chain(child_a, chain_len_a);
        let chain_len_b = state.prng.random::<u32>() % 5;
        let child_b = state.create_child_chain(child_b, chain_len_b);

        let node_ref_b = child_b.get_node_ref(INF).expect("child_b GetNodeRef").node_ref.unwrap();
        let result = child_a
            .is_alternate_for(
                fsysmem2::NodeIsAlternateForRequest {
                    node_ref: Some(node_ref_b),
                    ..Default::default()
                },
                INF,
            )
            .expect("child_a IsAlternateFor FIDL")
            .expect("child_a IsAlternateFor domain");
        assert_eq!(is_alternate_for, result.is_alternate.unwrap());
    }
}

#[cfg(not(test))]
pub(crate) const BOOTFS_TESTS: &[sysmem_test_common::BootfsTest] = sysmem_test_common::bootfs_tests![
    heap_amlogic_secure_v2,
    heap_amlogic_secure_mini_stress_v2,
    heap_amlogic_secure_only_supports_inaccessible_v2,
    heap_amlogic_secure_vdec_v2,
    non_overlapping_heap_lists_fails,
    cpu_usage_and_inaccessible_domain_supported_succeeds_v2,
    allocated_buffer_zero_in_ram_v2,
    default_attributes_v2,
    too_many_formats_v2,
    too_many_buffers_v2,
    basic_allocation_succeeds_v2,
    zero_min_size_bytes_fails_v2,
    zero_max_buffer_count_fails_in_v2,
    zero_required_min_coded_width_fails_in_v2,
    zero_required_min_coded_height_fails_in_v2,
    duplicate_constraints_fails_v2,
    attach_token_before_allocate_success_v2,
    attach_token_after_allocate_success_v2,
    attach_token_before_allocate_attached_failed_early_failure_v2,
    attach_token_before_allocate_failure_buffer_sizes_v2,
    attach_token_after_allocate_failure_buffer_sizes_v2,
    attach_token_before_allocate_success_buffer_counts_v2,
    attach_token_after_allocate_success_buffer_counts_v2,
    attach_token_before_allocate_failure_buffer_counts_v2,
    attach_token_after_allocate_failure_buffer_counts_v2,
    attach_token_selects_same_domain_as_initial_allocation_v2,
    set_dispensable_v2,
    is_alternate_for_false_v2,
    is_alternate_for_true_v2,
    is_alternate_for_mini_stress_v2,
];
