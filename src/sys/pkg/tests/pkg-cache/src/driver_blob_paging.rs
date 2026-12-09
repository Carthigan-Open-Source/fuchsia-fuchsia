// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::TestEnv;
use diagnostics_assertions::assert_data_tree;
use fuchsia_async as fasync;
use fuchsia_pkg_testing::PackageBuilder;
use refaults_vmo::PageFaultCounter;
use std::sync::atomic::Ordering;

#[fuchsia::test]
async fn driver_blob_paging_enabled() {
    let mut env = TestEnv::builder().fxblob().use_driver_blob_paging(true).build().await;
    env.block_until_started().await;

    let pager_stats_vmo = env.mocks.wait_for_pager_stats_vmo().await;
    let page_fault_counter = PageFaultCounter::from_vmo_readonly(pager_stats_vmo)
        .expect("PageFaultCounter::from_vmo_readonly failed");
    let faults_before = page_fault_counter.read_faults(Ordering::Relaxed);
    assert_eq!(page_fault_counter.read_refaults(Ordering::Relaxed), 0);

    let hierarchy = env.inspect_hierarchy().await;
    assert_data_tree!(
        hierarchy,
        root: contains {
            "driver_blob_paging_status": "active",
            "structured_config": contains {
                "use_driver_blob_paging": true,
                "startup_profiling_seconds": 0u64,
            }
        }
    );

    let content = "hello from driver blob paging".as_bytes();
    let extra_pages = vec![0xabu8; zx::system_get_page_size() as usize * 8];
    let blob_hash = fuchsia_merkle::root_from_slice(content);
    let pkg = PackageBuilder::new("driver-paged-pkg")
        .add_resource_at("data/hello.txt", content)
        .add_resource_at("data/pages.bin", extra_pages.as_slice())
        .build()
        .await
        .expect("build package failed");

    let dir = crate::get_and_verify_package(
        &env.proxies.package_cache,
        fidl_fuchsia_pkg::GcProtection::OpenPackageTracking,
        &pkg,
    )
    .await;

    // Verify that child VMOs created via BlobReader and via opening a package file share the same
    // underlying parent VMO.
    let reader_vmo = env
        .proxies
        .blob_reader
        .get_vmo(&blob_hash.into())
        .await
        .expect("get_vmo fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_vmo failed");
    let parent_koid = reader_vmo.info().expect("reader_vmo info failed").parent_koid;
    assert_ne!(parent_koid, zx::Koid::from_raw(zx::sys::ZX_KOID_INVALID));

    let file =
        fuchsia_fs::directory::open_file(&dir, "data/hello.txt", fidl_fuchsia_io::PERM_READABLE)
            .await
            .expect("open_file failed");
    let pkg_dir_vmo = file
        .get_backing_memory(fidl_fuchsia_io::VmoFlags::READ)
        .await
        .expect("get_backing_memory fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_backing_memory failed");
    // While `file` is open, pkg-cache holds an intermediate child VMO (`VmoBlob`) between the root
    // blob VMO and `pkg_dir_vmo`. Closing `file` drops that intermediate VMO, causing Zircon to
    // re-parent `pkg_dir_vmo` directly to the root blob VMO so both `parent_koid`s match.
    fuchsia_fs::file::close(file).await.expect("close file failed");
    assert_eq!(pkg_dir_vmo.info().expect("pkg_dir_vmo info failed").parent_koid, parent_koid);

    // Also verify that because `pkg_dir_vmo` is a child of `parent_koid`, dropping `reader_vmo`
    // does not trigger ZX_VMO_ZERO_CHILDREN eviction of the shared parent VMO in pkg-cache.
    drop(reader_vmo);
    let reader_vmo_2 = env
        .proxies
        .blob_reader
        .get_vmo(&blob_hash.into())
        .await
        .expect("get_vmo fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_vmo failed");
    assert_eq!(reader_vmo_2.info().expect("reader_vmo_2 info failed").parent_koid, parent_koid);

    assert_eq!(
        reader_vmo_2.read_to_vec::<u8>(0, content.len() as u64).expect("read_to_vec failed"),
        content
    );

    // `BlobPagerAndVerifier` increments the counter right after `zx_pager_supply_pages` unblocks
    // client reads, so wait for the delivery worker thread to record the faults from paging in the
    // package blobs (`data/pages.bin` alone spans 8 pages, exceeding the 4 `system_image` startup
    // pages even if any startup fault was still in flight when `faults_before` was sampled).
    while page_fault_counter.read_faults(Ordering::Relaxed) < faults_before + 8 {
        fasync::Timer::new(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(page_fault_counter.read_refaults(Ordering::Relaxed), 0);

    env.stop().await;
}

#[fuchsia::test]
async fn blob_reader_forwarding() {
    let mut env = TestEnv::builder().cpp_blobfs().use_driver_blob_paging(false).build().await;
    env.block_until_started().await;

    let content = "hello from blob reader forwarding".as_bytes();
    let blob_hash = fuchsia_merkle::root_from_slice(content);
    let () = env.blobfs.add_blob_from(blob_hash, content).await.unwrap();

    let reader_vmo = env
        .proxies
        .blob_reader
        .get_vmo(&blob_hash.into())
        .await
        .expect("get_vmo fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_vmo failed");
    assert_eq!(
        reader_vmo.read_to_vec::<u8>(0, content.len() as u64).expect("read_to_vec failed"),
        content
    );

    assert!(
        env.mocks.try_take_pager_stats_vmo().is_none(),
        "pkg-cache should not send pager stats VMO when driver blob paging is disabled"
    );

    env.stop().await;
}

fn make_incompressible_blob(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed;
    let mut data = vec![0u8; len];
    for chunk in data.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    data
}

async fn query_used_bytes(root: &fidl_fuchsia_io::DirectoryProxy) -> u64 {
    let (status, info) = root.query_filesystem().await.expect("query_filesystem fidl failed");
    zx::Status::ok(status).expect("query_filesystem failed");
    info.expect("missing FilesystemInfo").used_bytes
}

async fn wait_for_reclamation(
    root: &fidl_fuchsia_io::DirectoryProxy,
    used_before: u64,
    min_reclaimed: u64,
) {
    for _ in 0..200 {
        let used_now = query_used_bytes(root).await;
        if used_before.saturating_sub(used_now) >= min_reclaimed {
            return;
        }
        fasync::Timer::new(std::time::Duration::from_millis(25)).await;
    }
    let used_now = query_used_bytes(root).await;
    panic!(
        "expected at least {min_reclaimed} bytes reclaimed (before={used_before}, now={used_now})"
    );
}

#[fuchsia::test]
async fn driver_blob_paging_gc_evicts_cached_blob() {
    let env = TestEnv::builder().fxblob().use_driver_blob_paging(true).build().await;
    env.block_until_started().await;

    const BLOB_SIZE: usize = 512 * 1024;
    let content = make_incompressible_blob(0x1234_5678_9abc_def0, BLOB_SIZE);
    let blob_hash = fuchsia_merkle::root_from_slice(&content);
    env.write_to_blobfs(&blob_hash, &content).await;

    let blobfs_root = env.blobfs.root_dir_proxy().expect("root_dir_proxy failed");
    let used_with_blob = query_used_bytes(&blobfs_root).await;

    // Open and read the blob via BlobReader so BlobPagerAndVerifier caches it, then drop the VMO
    // so there are no remaining client references when GC runs.
    let vmo = env
        .proxies
        .blob_reader
        .get_vmo(&blob_hash.into())
        .await
        .expect("get_vmo fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_vmo failed");
    assert_eq!(vmo.read_to_vec::<u8>(0, 4096).expect("read_to_vec failed"), &content[..4096]);
    drop(vmo);

    // Run GC; pkg-cache must unlink the blob, evict it from BlobPagerAndVerifier, and close its
    // MappingSession key so Fxfs reclaims the blob's space.
    env.proxies.space_manager.gc().await.expect("gc fidl failed").expect("gc failed");
    assert!(!env.blobfs.list_blobs().unwrap().contains(&blob_hash));

    // A subsequent GetVmo must miss the pager cache and observe NOT_FOUND.
    let err = env
        .proxies
        .blob_reader
        .get_vmo(&blob_hash.into())
        .await
        .expect("get_vmo fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect_err("expected NOT_FOUND for GC'd blob");
    assert_eq!(err, zx::Status::NOT_FOUND);

    wait_for_reclamation(&blobfs_root, used_with_blob, (BLOB_SIZE / 2) as u64).await;

    env.stop().await;
}

#[fuchsia::test]
async fn driver_blob_paging_gc_reclaims_space_after_held_vmo_drops() {
    let env = TestEnv::builder().fxblob().use_driver_blob_paging(true).build().await;
    env.block_until_started().await;

    const BLOB_SIZE: usize = 512 * 1024;
    let content = make_incompressible_blob(0xfedc_ba98_7654_3210, BLOB_SIZE);
    let blob_hash = fuchsia_merkle::root_from_slice(&content);
    env.write_to_blobfs(&blob_hash, &content).await;

    let blobfs_root = env.blobfs.root_dir_proxy().expect("root_dir_proxy failed");
    let used_with_blob = query_used_bytes(&blobfs_root).await;

    // Hold a client VMO open across GC.
    let vmo = env
        .proxies
        .blob_reader
        .get_vmo(&blob_hash.into())
        .await
        .expect("get_vmo fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_vmo failed");
    assert_eq!(vmo.read_to_vec::<u8>(0, 4096).expect("read_to_vec failed"), &content[..4096]);

    env.proxies.space_manager.gc().await.expect("gc fidl failed").expect("gc failed");
    assert!(!env.blobfs.list_blobs().unwrap().contains(&blob_hash));

    // New opens must observe NOT_FOUND even while the existing VMO is still held.
    let err = env
        .proxies
        .blob_reader
        .get_vmo(&blob_hash.into())
        .await
        .expect("get_vmo fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect_err("expected NOT_FOUND for GC'd blob");
    assert_eq!(err, zx::Status::NOT_FOUND);

    // The held VMO must remain readable (including pages not previously faulted in), and the
    // blob's disk space must remain allocated until the last client VMO drops.
    let tail_offset = 256 * 1024;
    assert_eq!(
        vmo.read_to_vec::<u8>(tail_offset as u64, 4096).expect("read_to_vec after gc failed"),
        &content[tail_offset..tail_offset + 4096]
    );
    let used_while_held = query_used_bytes(&blobfs_root).await;
    assert!(
        used_with_blob.saturating_sub(used_while_held) < (BLOB_SIZE / 2) as u64,
        "expected blob space to remain allocated while VMO is held (before={used_with_blob}, while_held={used_while_held})"
    );

    // Dropping the last client VMO must close the evicted mapping immediately (without retaining it
    // in `unreferenced_lru`) so Fxfs reclaims the blob's space.
    drop(vmo);
    wait_for_reclamation(&blobfs_root, used_with_blob, (BLOB_SIZE / 2) as u64).await;

    env.stop().await;
}

#[fuchsia::test]
async fn cache_control_unavailable_without_driver_blob_paging() {
    let env = TestEnv::builder().cpp_blobfs().use_driver_blob_paging(false).build().await;
    env.block_until_started().await;

    let err = env
        .proxies
        .cache_control
        .clear_caches()
        .await
        .expect_err("expected PEER_CLOSED when driver blob paging is disabled");
    assert!(err.is_closed(), "expected closed channel error, got {err:?}");

    env.stop().await;
}

#[fuchsia::test]
async fn cache_control_clear_caches_evicts_unreferenced_blobs() {
    let env = TestEnv::builder().fxblob().use_driver_blob_paging(true).build().await;
    env.block_until_started().await;

    let unreferenced_content = "unreferenced blob content".as_bytes();
    let unreferenced_hash = fuchsia_merkle::root_from_slice(unreferenced_content);
    let referenced_content = "referenced blob content".as_bytes();
    let referenced_hash = fuchsia_merkle::root_from_slice(referenced_content);

    let pkg = PackageBuilder::new("clear-caches-pkg")
        .add_resource_at("data/unreferenced.txt", unreferenced_content)
        .add_resource_at("data/referenced.txt", referenced_content)
        .build()
        .await
        .expect("build package failed");

    let _dir = crate::get_and_verify_package(
        &env.proxies.package_cache,
        fidl_fuchsia_pkg::GcProtection::OpenPackageTracking,
        &pkg,
    )
    .await;

    // Open and drop the unreferenced blob; it should remain cached in BlobPagerAndVerifier's LRU.
    let vmo = env
        .proxies
        .blob_reader
        .get_vmo(&unreferenced_hash.into())
        .await
        .expect("get_vmo fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_vmo failed");
    let unreferenced_koid = vmo.info().expect("vmo info failed").parent_koid;
    drop(vmo);

    let vmo_cached = env
        .proxies
        .blob_reader
        .get_vmo(&unreferenced_hash.into())
        .await
        .expect("get_vmo fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_vmo failed");
    assert_eq!(vmo_cached.info().expect("vmo_cached info failed").parent_koid, unreferenced_koid);
    drop(vmo_cached);

    // Keep a handle to the referenced blob open across ClearCaches.
    let referenced_vmo = env
        .proxies
        .blob_reader
        .get_vmo(&referenced_hash.into())
        .await
        .expect("get_vmo fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_vmo failed");
    let referenced_koid = referenced_vmo.info().expect("referenced_vmo info failed").parent_koid;

    env.proxies
        .cache_control
        .clear_caches()
        .await
        .expect("clear_caches fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("clear_caches failed");

    // The referenced blob must not have been evicted.
    let referenced_vmo_2 = env
        .proxies
        .blob_reader
        .get_vmo(&referenced_hash.into())
        .await
        .expect("get_vmo fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_vmo failed");
    assert_eq!(
        referenced_vmo_2.info().expect("referenced_vmo_2 info failed").parent_koid,
        referenced_koid
    );

    // The unreferenced blob should have been evicted, so re-opening creates a new parent VMO.
    let unreferenced_vmo_2 = env
        .proxies
        .blob_reader
        .get_vmo(&unreferenced_hash.into())
        .await
        .expect("get_vmo fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_vmo failed");
    assert_ne!(
        unreferenced_vmo_2.info().expect("unreferenced_vmo_2 info failed").parent_koid,
        unreferenced_koid
    );
    assert_eq!(
        unreferenced_vmo_2
            .read_to_vec::<u8>(0, unreferenced_content.len() as u64)
            .expect("read_to_vec failed"),
        unreferenced_content
    );

    env.stop().await;
}
