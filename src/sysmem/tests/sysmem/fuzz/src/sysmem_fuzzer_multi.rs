// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Multi-participant in-process sysmem fuzzer.

use arbitrary::{Arbitrary, Unstructured};
use fidl::endpoints::{Proxy as _, create_endpoints};
use fidl_fuchsia_sysmem2 as fsysmem2;
use sysmem_fuzz_common::{arbitrary_v2_constraints, connect_v2_allocator, with_inproc_sysmem};

// TODO(https://fxbug.dev/590948474): Use #[fuzz] from //src/lib/fuzzing/rust:fuzz once
// //src/sysmem/* is added to its visibility list.
const _: () = {
    #[cfg(fuzz_target = "sysmem_fuzzer_multi")]
    // SAFETY: This symbol is only exported once because we only compile one fuzz target at a time.
    #[unsafe(no_mangle)]
    pub extern "C" fn LLVMFuzzerTestOneInput(data: *const u8, size: usize) -> i32 {
        let data = if data.is_null() || size == 0 {
            &[]
        } else {
            // SAFETY: libFuzzer passes a valid, immutable buffer of `size` bytes for the duration
            // of this callback.
            unsafe { std::slice::from_raw_parts(data, size) }
        };
        sysmem_fuzzer_multi(data);
        0
    }
};

/// Multi-participant sysmem fuzzer exercising three participants on one shared collection (setting
/// independent fuzzed or empty constraints across separate `Allocator` connections, checking pre-
/// and post-allocation status, and releasing cleanly).
#[cfg(fuzz_target = "sysmem_fuzzer_multi")]
fn sysmem_fuzzer_multi(data: &[u8]) {
    let mut u = Unstructured::new(data);
    if u.len() < 4 {
        return;
    }
    let Ok(set_c1) = u.int_in_range(0u8..=7).map(|v| v != 7) else {
        return;
    };
    let Ok(set_c2) = u.int_in_range(0u8..=7).map(|v| v != 7) else {
        return;
    };
    let Ok(set_c3) = bool::arbitrary(&mut u) else {
        return;
    };
    let Ok(attenuate_c2_write) = bool::arbitrary(&mut u) else {
        return;
    };

    let c1 = if set_c1 {
        let Ok(c) = arbitrary_v2_constraints(&mut u) else {
            return;
        };
        Some(c)
    } else {
        None
    };
    let c2 = if set_c2 {
        let Ok(c) = arbitrary_v2_constraints(&mut u) else {
            return;
        };
        Some(c)
    } else {
        None
    };
    let c3 = if set_c3 {
        let Ok(c) = arbitrary_v2_constraints(&mut u) else {
            return;
        };
        Some(c)
    } else {
        None
    };

    with_inproc_sysmem(async move |sysmem| {
        let alloc_1 = connect_v2_allocator(sysmem);
        let (tok_client_1, tok_server_1) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        // Client 1 creates a token and new LogicalBufferCollection using
        // AllocateSharedCollection().
        if alloc_1
            .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
                token_request: Some(tok_server_1),
                ..Default::default()
            })
            .is_err()
        {
            return;
        }
        let tok_1 = tok_client_1.into_proxy();

        // Client 1 duplicates its token and gives the duplicates to clients 2 and 3 (this fuzzer
        // is single-process, so all clients share one process; normally tokens would be
        // transferred across processes).
        let c2_rights_mask = if attenuate_c2_write {
            zx::Rights::from_bits_retain(u32::MAX) & !zx::Rights::WRITE
        } else {
            zx::Rights::SAME_RIGHTS
        };
        let (tok_client_2, tok_server_2) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        if tok_1
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(c2_rights_mask),
                token_request: Some(tok_server_2),
                ..Default::default()
            })
            .is_err()
        {
            return;
        }
        let (tok_client_3, tok_server_3) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        if tok_1
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(tok_server_3),
                ..Default::default()
            })
            .is_err()
        {
            return;
        }

        let Ok(tok_1_client_end) = tok_1.into_client_end() else {
            return;
        };
        let (coll_client_1, coll_server_1) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        if alloc_1
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(tok_1_client_end),
                buffer_collection_request: Some(coll_server_1),
                ..Default::default()
            })
            .is_err()
        {
            return;
        }
        let coll_1 = coll_client_1.into_proxy();
        if coll_1
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: c1,
                ..Default::default()
            })
            .is_err()
        {
            return;
        }

        // Client 2 connects to sysmem separately.
        let alloc_2 = connect_v2_allocator(sysmem);
        // Perform Sync() as late as possible, just before BindSharedCollection() via alloc_2.
        // Without this Sync(), BindSharedCollection() might arrive before the Duplicate() that
        // delivered token_2 and token_3 to sysmem, causing sysmem to not recognize the tokens.
        if coll_1.sync().await.is_err() {
            return;
        }

        let (coll_client_2, coll_server_2) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        if alloc_2
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(tok_client_2),
                buffer_collection_request: Some(coll_server_2),
                ..Default::default()
            })
            .is_err()
        {
            return;
        }
        let coll_2 = coll_client_2.into_proxy();

        let (coll_client_3, coll_server_3) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        if alloc_2
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(tok_client_3),
                buffer_collection_request: Some(coll_server_3),
                ..Default::default()
            })
            .is_err()
        {
            return;
        }
        let coll_3 = coll_client_3.into_proxy();

        if coll_3
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: c3,
                ..Default::default()
            })
            .is_err()
        {
            return;
        }

        // Not all constraints have been supplied yet, so buffers haven't been allocated yet.
        let _ = coll_1.check_all_buffers_allocated().await;
        let _ = coll_2.check_all_buffers_allocated().await;

        if coll_2
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: c2,
                ..Default::default()
            })
            .is_err()
        {
            return;
        }

        // Only after all participants have called SetConstraints() will allocation succeed.
        // This is the first round-trip to/from sysmem after constraints; a failure here can be
        // due to any step above failing asynchronously.
        if !matches!(coll_1.wait_for_all_buffers_allocated().await, Ok(Ok(_))) {
            return;
        }
        assert!(matches!(coll_1.check_all_buffers_allocated().await, Ok(Ok(()))));
        assert!(matches!(coll_2.check_all_buffers_allocated().await, Ok(Ok(()))));
        let info_2 = coll_2
            .wait_for_all_buffers_allocated()
            .await
            .expect("coll_2 wait_for_all_buffers_allocated FIDL")
            .expect("coll_2 wait_for_all_buffers_allocated");
        let _ = coll_3
            .wait_for_all_buffers_allocated()
            .await
            .expect("coll_3 wait_for_all_buffers_allocated FIDL")
            .expect("coll_3 wait_for_all_buffers_allocated");
        if attenuate_c2_write
            && let Some(buffers) =
                info_2.buffer_collection_info.as_ref().and_then(|info| info.buffers.as_ref())
        {
            for buf in buffers {
                if let Some(vmo) = buf.vmo.as_ref() {
                    let rights = vmo.basic_info().expect("vmo basic_info").rights;
                    assert!(
                        !rights.contains(zx::Rights::WRITE),
                        "expected zx::Rights::WRITE stripped from attenuated coll_2 VMO, got {rights:?}"
                    );
                }
            }
        }

        // Release and drop coll_3, then sync coll_1 so the server processes coll_3's Release and
        // channel closure on the LocalExecutor before SysmemServer shuts down.
        let _ = coll_3.release();
        drop(coll_3);
        let _ = coll_1.sync().await;
    });
}
