// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Single-participant in-process sysmem fuzzer.

use arbitrary::{Arbitrary, Unstructured};
use fidl::endpoints::create_endpoints;
#[allow(deprecated)]
use fidl_fuchsia_sysmem as fsysmem;
use fidl_fuchsia_sysmem2 as fsysmem2;
use sysmem_fuzz_common::{
    arbitrary_v1_constraints, arbitrary_v2_constraints, connect_v1_allocator, connect_v2_allocator,
    default_v1_buffer_collection_constraints, with_inproc_sysmem,
};

enum SingleFuzzInput {
    #[allow(deprecated)]
    V1 {
        has_constraints: bool,
        constraints: Box<fsysmem::BufferCollectionConstraints>,
    },
    V2 {
        constraints: Option<fsysmem2::BufferCollectionConstraints>,
    },
}

// TODO(https://fxbug.dev/590948474): Use #[fuzz] from //src/lib/fuzzing/rust:fuzz once
// //src/sysmem/* is added to its visibility list.
const _: () = {
    #[cfg(fuzz_target = "sysmem_fuzzer")]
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
        sysmem_fuzzer(data);
        0
    }
};

/// Single-participant sysmem fuzzer exercising both V1 and V2 `BufferCollection` constraint
/// negotiation directly against an in-process `SysmemServer` instance.
#[cfg(fuzz_target = "sysmem_fuzzer")]
fn sysmem_fuzzer(data: &[u8]) {
    let mut u = Unstructured::new(data);
    if u.len() < 2 {
        return;
    }
    let Ok(use_v1) = bool::arbitrary(&mut u) else {
        return;
    };
    // Bias toward setting constraints (7/8) while still exercising null constraints (1/8).
    let Ok(set_constraints) = u.int_in_range(0u8..=7).map(|v| v != 7) else {
        return;
    };

    let input = if use_v1 {
        #[allow(deprecated)]
        let constraints = if set_constraints {
            let Ok(c) = arbitrary_v1_constraints(&mut u) else {
                return;
            };
            c
        } else {
            default_v1_buffer_collection_constraints()
        };
        SingleFuzzInput::V1 { has_constraints: set_constraints, constraints: Box::new(constraints) }
    } else {
        let constraints = if set_constraints {
            let Ok(c) = arbitrary_v2_constraints(&mut u) else {
                return;
            };
            Some(c)
        } else {
            None
        };
        SingleFuzzInput::V2 { constraints }
    };

    with_inproc_sysmem(async move |sysmem| match input {
        SingleFuzzInput::V1 { has_constraints, constraints } => {
            #[allow(deprecated)]
            {
                let alloc = connect_v1_allocator(sysmem);
                let (tok_client, tok_server) =
                    create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
                if alloc.allocate_shared_collection(tok_server).is_err() {
                    return;
                }
                let (coll_client, coll_server) =
                    create_endpoints::<fsysmem::BufferCollectionMarker>();
                if alloc.bind_shared_collection(tok_client, coll_server).is_err() {
                    return;
                }
                let coll = coll_client.into_proxy();
                if coll.set_constraints(has_constraints, &constraints).is_err() {
                    return;
                }
                // First round-trip to/from sysmem; a failure here can be due to any step above
                // failing asynchronously.
                let _ = coll.wait_for_buffers_allocated().await;
            }
        }
        SingleFuzzInput::V2 { constraints } => {
            let alloc = connect_v2_allocator(sysmem);
            let (tok_client, tok_server) =
                create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
            if alloc
                .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
                    token_request: Some(tok_server),
                    ..Default::default()
                })
                .is_err()
            {
                return;
            }
            let (coll_client, coll_server) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
            if alloc
                .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                    token: Some(tok_client),
                    buffer_collection_request: Some(coll_server),
                    ..Default::default()
                })
                .is_err()
            {
                return;
            }
            let coll = coll_client.into_proxy();
            if coll
                .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints,
                    ..Default::default()
                })
                .is_err()
            {
                return;
            }
            let _ = coll.wait_for_all_buffers_allocated().await;
        }
    });
}
