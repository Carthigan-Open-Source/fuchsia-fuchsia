// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! This module tests the -push package resolver's ability to resolve upgradable packages.

use assert_matches::assert_matches;
use diagnostics_assertions::{AnyProperty, assert_data_tree, tree_assertion};
use fidl_fuchsia_io as fio;
use fidl_fuchsia_pkg as fpkg;

#[fuchsia::test]
async fn set_then_resolve() {
    let env = crate::TestEnv::builder().enable_upgradable_packages().build().await;
    let subpkg = fuchsia_pkg_testing::PackageBuilder::new("upgradable-subpackage")
        .add_resource_at("sub-blob", "sub-blob-contents".as_bytes())
        .build()
        .await
        .unwrap();
    let upgradable_pkg = fuchsia_pkg_testing::PackageBuilder::new("test-package")
        .add_subpackage("my-subpackage", &subpkg)
        .add_resource_at("upgradable-blob", "upgradable-blob-contents".as_bytes())
        .build()
        .await
        .unwrap();
    let () = upgradable_pkg.write_to_blobfs(&env.blobfs).await;

    let () = env.set_upgradable_urls([upgradable_pkg.pinned_fuchsia_url()]).await.unwrap();
    let (upgradable_dir, context) =
        env.resolve_push("fuchsia-pkg://fuchsia.com/test-package").await.unwrap();
    let () = upgradable_pkg.verify_contents(&upgradable_dir).await.unwrap();

    let (sub_dir, _sub_context) =
        env.resolve_with_context_push("my-subpackage", &context).await.unwrap();
    let () = subpkg.verify_contents(&sub_dir).await.unwrap();
}

#[fuchsia::test]
async fn cache_fallback_then_upgrade() {
    let cache_fallback_pkg = fuchsia_pkg_testing::PackageBuilder::new("test-package")
        .add_resource_at("fallback-blob", "fallback-blob-contents".as_bytes())
        .build()
        .await
        .unwrap();
    let system_image_pkg = fuchsia_pkg_testing::SystemImageBuilder::new()
        .cache_packages(&[&cache_fallback_pkg])
        .build()
        .await;
    let env = crate::TestEnv::builder()
        .enable_upgradable_packages()
        .blobfs_from_system_image_and_extra_packages(&system_image_pkg, &[&cache_fallback_pkg])
        .await
        .build()
        .await;

    // Push resolver should resolve the fallback without contacting the TUF authority.
    let () = env.set_upgradable_urls([] as [&str; 0]).await.unwrap();
    let (fallback_dir, _context) =
        env.resolve_push("fuchsia-pkg://fuchsia.com/test-package").await.unwrap();
    let () = cache_fallback_pkg.verify_contents(&fallback_dir).await.unwrap();
    assert_eq!(env.mocks.pkg_authority.get_history_clone(), Vec::<String>::new());

    // Push resolver should resolve the new version after it is registered.
    let upgraded_pkg = fuchsia_pkg_testing::PackageBuilder::new("test-package")
        .add_resource_at("upgraded-blob", "upgraded-blob-contents".as_bytes())
        .build()
        .await
        .unwrap();
    let () = upgraded_pkg.write_to_blobfs(&env.blobfs).await;
    let () = env.set_upgradable_urls([upgraded_pkg.pinned_fuchsia_url()]).await.unwrap();
    let (upgraded_dir, _context) =
        env.resolve_push("fuchsia-pkg://fuchsia.com/test-package").await.unwrap();
    let () = upgraded_pkg.verify_contents(&upgraded_dir).await.unwrap();
    assert_matches!(cache_fallback_pkg.verify_contents(&upgraded_dir).await, Err(_));
}

#[fuchsia::test]
async fn set_upgradable_urls_ignore_base_packages_and_invalid_urls() {
    let base_pkg =
        fuchsia_pkg_testing::PackageBuilder::new("a-base-package").build().await.unwrap();
    let upgradable_pkg =
        fuchsia_pkg_testing::PackageBuilder::new("upgradable-package").build().await.unwrap();
    let system_image_pkg =
        fuchsia_pkg_testing::SystemImageBuilder::new().static_packages(&[&base_pkg]).build().await;
    let env = crate::TestEnv::builder()
        .enable_upgradable_packages()
        .blobfs_from_system_image_and_extra_packages(
            &system_image_pkg,
            &[&base_pkg, &upgradable_pkg],
        )
        .await
        .build()
        .await;

    assert_matches!(
        env.set_upgradable_urls([
            base_pkg.pinned_fuchsia_url().to_string(),
            upgradable_pkg.pinned_fuchsia_url().to_string(),
            "".into(),
            "http://fuchsia.com/wrong-scheme".into(),
            "fuchsia-pkg://fuchsia.com/unpinned".into()
        ])
        .await,
        Err(fpkg::SetUpgradableUrlsError::PartialSet)
    );

    // Upgradable package resolution is unblocked even though set returned Err(PartialSet).
    let (dir, _context) =
        env.resolve_push("fuchsia-pkg://fuchsia.com/upgradable-package").await.unwrap();
    let () = upgradable_pkg.verify_contents(&dir).await.unwrap();

    // Push resolver does not resolve base packages.
    assert_matches!(
        env.resolve_push("fuchsia-pkg://fuchsia.com/a-base-package").await,
        Err(fpkg::ResolveError::PackageNotFound)
    );
}

#[fuchsia::test]
async fn gc_protection() {
    let env = crate::TestEnv::builder().enable_upgradable_packages().build().await;
    let subpkg0 = fuchsia_pkg_testing::PackageBuilder::new("subpkg0")
        .add_resource_at("sub0-blob", "sub0-blob-contents".as_bytes())
        .build()
        .await
        .unwrap();
    let pkg0 = fuchsia_pkg_testing::PackageBuilder::new("test-package")
        .add_subpackage("my-subpackage", &subpkg0)
        .add_resource_at("pkg0-blob", "pkg0-blob-contents".as_bytes())
        .build()
        .await
        .unwrap();
    let () = pkg0.write_to_blobfs(&env.blobfs).await;
    let () = env.set_upgradable_urls([pkg0.pinned_fuchsia_url()]).await.unwrap();

    let (pkg0_dir, pkg0_context) =
        env.resolve_push("fuchsia-pkg://fuchsia.com/test-package").await.unwrap();
    let () = pkg0.verify_contents(&pkg0_dir).await.unwrap();

    // Upgrade the URL to `pkg1`; `pkg0` is no longer in the upgradable index, but open package
    // tracking keeps `pkg0` and its subpackage protected while `pkg0_dir` is open.
    let pkg1 = fuchsia_pkg_testing::PackageBuilder::new("test-package")
        .add_resource_at("pkg1-blob", "pkg1-blob-contents".as_bytes())
        .build()
        .await
        .unwrap();
    let () = pkg1.write_to_blobfs(&env.blobfs).await;
    let () = env.set_upgradable_urls([pkg1.pinned_fuchsia_url()]).await.unwrap();

    let () = env.proxies.space_manager.gc().await.unwrap().unwrap();
    assert!(env.blobfs.list_blobs().unwrap().is_superset(&pkg0.list_blobs()));
    assert!(env.blobfs.list_blobs().unwrap().is_superset(&pkg1.list_blobs()));

    let (sub0_dir, _) =
        env.resolve_with_context_push("my-subpackage", &pkg0_context).await.unwrap();
    let () = subpkg0.verify_contents(&sub0_dir).await.unwrap();

    // Closing `pkg0_dir` allows GC to delete `pkg0`'s own blobs while `sub0_dir` keeps `subpkg0`
    // protected.
    drop(pkg0_dir);
    let () = env.wait_for_package_to_close(pkg0.hash()).await;
    let () = env.proxies.space_manager.gc().await.unwrap().unwrap();
    assert!(
        env.blobfs.list_blobs().unwrap().is_disjoint(&(&pkg0.list_blobs() - &subpkg0.list_blobs()))
    );
    let () = subpkg0.verify_contents(&sub0_dir).await.unwrap();

    // Closing `sub0_dir` allows GC to delete `subpkg0`'s blobs while keeping `pkg1`.
    drop(sub0_dir);
    let () = env.wait_for_package_to_close(subpkg0.hash()).await;
    let () = env.proxies.space_manager.gc().await.unwrap().unwrap();
    assert!(env.blobfs.list_blobs().unwrap().is_disjoint(&pkg0.list_blobs()));
    assert!(env.blobfs.list_blobs().unwrap().is_superset(&pkg1.list_blobs()));
}

#[test_case::test_case(true; "enabled")]
#[test_case::test_case(false; "disabled")]
#[fuchsia::test]
async fn executability_enforcement(enforcement_enabled: bool) {
    let sub_pkg = fuchsia_pkg_testing::PackageBuilder::new("upgradable-sub-package")
        .add_resource_at("sub-blob", "sub-blob-contents".as_bytes())
        .build()
        .await
        .unwrap();
    let upgradable_pkg = fuchsia_pkg_testing::PackageBuilder::new("upgradable-package")
        .add_subpackage("my-subpackage", &sub_pkg)
        .add_resource_at("upgradable-blob", "upgradable-blob-contents".as_bytes())
        .build()
        .await
        .unwrap();
    let mut system_image_package = fuchsia_pkg_testing::SystemImageBuilder::new();
    if !enforcement_enabled {
        system_image_package = system_image_package.pkgfs_disable_executability_restrictions();
    }
    let system_image_package = system_image_package.build().await;
    let env = crate::TestEnv::builder()
        .enable_upgradable_packages()
        .blobfs_from_system_image_and_extra_packages(&system_image_package, &[&upgradable_pkg])
        .await
        .build()
        .await;
    let () = env.set_upgradable_urls([upgradable_pkg.pinned_fuchsia_url()]).await.unwrap();

    async fn get_flags(dir: &fio::DirectoryProxy) -> fio::Flags {
        dir.get_flags().await.unwrap().unwrap() & fio::MASK_KNOWN_PERMISSIONS
    }

    let expected_flags = if enforcement_enabled {
        fio::PERM_READABLE
    } else {
        fio::PERM_READABLE | fio::PERM_EXECUTABLE
    };

    let (dir, context) =
        env.resolve_push("fuchsia-pkg://fuchsia.com/upgradable-package").await.unwrap();
    assert_eq!(get_flags(&dir).await, expected_flags);
    let (sub_dir, _) = env.resolve_with_context_push("my-subpackage", &context).await.unwrap();
    assert_eq!(get_flags(&sub_dir).await, expected_flags);
}

#[fuchsia::test]
async fn pinned_url_rejected() {
    let env = crate::TestEnv::builder().enable_upgradable_packages().build().await;
    let upgradable_pkg =
        fuchsia_pkg_testing::PackageBuilder::new("test-package").build().await.unwrap();
    let () = upgradable_pkg.write_to_blobfs(&env.blobfs).await;
    let () = env.set_upgradable_urls([upgradable_pkg.pinned_fuchsia_url()]).await.unwrap();

    assert_matches!(
        env.resolve_push(&upgradable_pkg.pinned_fuchsia_url().to_string()).await,
        Err(fpkg::ResolveError::InvalidUrl)
    );
}

#[fuchsia::test]
async fn disabled_returns_package_not_found() {
    let cache_pkg = fuchsia_pkg_testing::PackageBuilder::new("test-package").build().await.unwrap();
    let system_image_pkg =
        fuchsia_pkg_testing::SystemImageBuilder::new().cache_packages(&[&cache_pkg]).build().await;
    let env = crate::TestEnv::builder()
        .blobfs_from_system_image_and_extra_packages(&system_image_pkg, &[&cache_pkg])
        .await
        .build()
        .await;

    assert_matches!(
        env.resolve_push("fuchsia-pkg://fuchsia.com/test-package").await,
        Err(fpkg::ResolveError::PackageNotFound)
    );
}

#[fuchsia::test]
async fn get_hash_not_supported() {
    let env = crate::TestEnv::builder().enable_upgradable_packages().build().await;
    let upgradable_pkg =
        fuchsia_pkg_testing::PackageBuilder::new("test-package").build().await.unwrap();
    let () = upgradable_pkg.write_to_blobfs(&env.blobfs).await;
    let () = env.set_upgradable_urls([upgradable_pkg.pinned_fuchsia_url()]).await.unwrap();

    assert_eq!(
        env.proxies
            .push_package_resolver
            .get_hash(&fpkg::PackageUrl { url: "fuchsia-pkg://fuchsia.com/test-package".into() })
            .await
            .unwrap(),
        Err(zx::Status::NOT_SUPPORTED.into_raw())
    );
}

#[fuchsia::test]
async fn inspect() {
    let env = crate::TestEnv::builder().enable_upgradable_packages().build().await;
    let upgradable_pkg = fuchsia_pkg_testing::PackageBuilder::new("test-package")
        .add_resource_at("blob", "blob-contents".as_bytes())
        .build()
        .await
        .unwrap();
    let () = upgradable_pkg.write_to_blobfs(&env.blobfs).await;

    // Start resolving before `set_upgradable_urls` so the resolve blocks in `active`.
    let (pkg_dir, server_end) = fidl::endpoints::create_proxy();
    let resolve_fut = env
        .proxies
        .push_package_resolver
        .resolve("fuchsia-pkg://fuchsia.com/test-package", server_end);

    let _ = env
        .wait_for_and_return_inspect_state(tree_assertion!(
            "root": contains {
                "fuchsia.pkg.PackageResolver-push": {
                    "active": {
                        "0": {
                            "start_boot_ns": AnyProperty,
                            "url": "fuchsia-pkg://fuchsia.com/test-package",
                        },
                    },
                    "recent": {},
                },
            }
        ))
        .await;

    let () = env.set_upgradable_urls([upgradable_pkg.pinned_fuchsia_url()]).await.unwrap();
    let _context = resolve_fut.await.unwrap().unwrap();
    let () = upgradable_pkg.verify_contents(&pkg_dir).await.unwrap();

    assert_matches!(
        env.resolve_push("fuchsia-pkg://fuchsia.com/missing-package").await,
        Err(fpkg::ResolveError::PackageNotFound)
    );

    assert_data_tree!(
        env.inspect_hierarchy().await,
        "root": contains {
            "fuchsia.pkg.PackageResolver-push": {
                "active": {},
                "recent": {
                    "0": {
                        "start_boot_ns": AnyProperty,
                        "url": "fuchsia-pkg://fuchsia.com/test-package",
                        "hash": upgradable_pkg.hash().to_string(),
                        "result": "success",
                        "end_boot_ns": AnyProperty,
                    },
                    "1": {
                        "start_boot_ns": AnyProperty,
                        "url": "fuchsia-pkg://fuchsia.com/missing-package",
                        "result": "error: the package URL was not found in the upgradable index",
                        "end_boot_ns": AnyProperty,
                    },
                },
            },
        }
    );
}
