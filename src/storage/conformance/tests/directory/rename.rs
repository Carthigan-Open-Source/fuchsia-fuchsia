// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_io as fio;
use io_conformance_util::flags::Rights;
use io_conformance_util::test_harness::TestHarness;
use io_conformance_util::*;

#[fuchsia::test]
async fn rename_with_sufficient_rights() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_modify_directory || !harness.config.supports_get_token {
        return;
    }
    let contents = "abcdef".as_bytes();

    let combinations = harness.dir_rights.combinations_containing(fio::RW_STAR_DIR);
    assert!(!combinations.is_empty());
    for flags in combinations {
        let entries = vec![
            directory("src", vec![file("old.txt", contents.to_vec())]),
            directory("dest", vec![]),
        ];
        let dir = harness.get_directory(entries, harness.dir_rights.all_flags());
        let src_dir = dir.open_node::<fio::DirectoryMarker>("src", flags, None).await.unwrap();
        let dest_dir = dir.open_node::<fio::DirectoryMarker>("dest", flags, None).await.unwrap();
        let dest_token = get_token(&dest_dir).await;

        // Rename src/old.txt -> dest/new.txt.
        let status = src_dir
            .rename("old.txt", zx::Event::from(dest_token), "new.txt")
            .await
            .expect("rename failed");
        assert!(status.is_ok());

        // Check dest/new.txt was created and has correct contents.
        assert_eq!(read_file(&dir, "dest/new.txt").await, contents);

        // Check src/old.txt no longer exists.
        assert_eq!(
            dir.open_node::<fio::FileMarker>("src/old.txt", fio::PERM_READABLE, None)
                .await
                .unwrap_err(),
            zx::Status::NOT_FOUND
        );
    }
}

#[fuchsia::test]
async fn rename_with_insufficient_rights() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_modify_directory || !harness.config.supports_get_token {
        return;
    }
    let contents = "abcdef".as_bytes();
    let combinations = harness.dir_rights.combinations_without(fio::W_STAR_DIR);
    assert!(!combinations.is_empty());
    for flags in combinations {
        let entries = vec![
            directory("src", vec![file("old.txt", contents.to_vec())]),
            directory("dest", vec![]),
        ];
        let dir = harness.get_directory(entries, harness.dir_rights.all_flags());
        let src_dir = dir.open_node::<fio::DirectoryMarker>("src", flags, None).await.unwrap();
        let dest_dir = dir
            .open_node::<fio::DirectoryMarker>("dest", harness.dir_rights.all_flags(), None)
            .await
            .unwrap();
        let dest_token = get_token(&dest_dir).await;

        // Renaming "src/old.txt" to "dest/new.txt" should fail as we lack MODIFY_DIRECTORY rights
        // on src_dir.
        let status = src_dir
            .rename("old.txt", zx::Event::from(dest_token), "new.txt")
            .await
            .expect("rename failed");
        assert!(status.is_err());
        assert_eq!(status.err().unwrap(), zx::Status::ACCESS_DENIED.into_raw());
    }
}

#[fuchsia::test]
async fn io2_rename() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_modify_directory || !harness.config.supports_get_token {
        return;
    }
    let contents = b"abcdef";
    let entries = vec![
        directory("src", vec![file(TEST_FILE, contents.to_vec()), directory("subdir", vec![])]),
        directory("dest", vec![]),
    ];
    let dir = harness.get_directory(entries, harness.dir_rights.all_flags());
    let full_src = dir
        .open_node::<fio::DirectoryMarker>("src", harness.dir_rights.all_flags(), None)
        .await
        .expect("open src failed");
    let full_dest = dir
        .open_node::<fio::DirectoryMarker>("dest", harness.dir_rights.all_flags(), None)
        .await
        .expect("open dest failed");
    let modify_only_dest = dir
        .open_node::<fio::DirectoryMarker>("dest", fio::Flags::PERM_MODIFY_DIRECTORY, None)
        .await
        .expect("open modify-only dest failed");

    let all_rights = Rights::new(fio::RW_STAR_DIR);

    for rights in all_rights.combinations() {
        let src_dir =
            dir.open_node::<fio::DirectoryMarker>("src", rights, None).await.expect("open failed");

        let file_res = src_dir
            .rename(TEST_FILE, zx::Event::from(get_token(&full_dest).await), TEST_FILE)
            .await
            .expect("rename fidl failed");
        let dir_res = src_dir
            .rename("subdir", zx::Event::from(get_token(&full_dest).await), "subdir")
            .await
            .expect("rename fidl failed");

        if rights == all_rights.all_flags() {
            // Cross-directory rename requires *all* of fio::RW_STAR_DIR on the source directory
            // to prevent rights escalation.
            file_res.unwrap_or_else(|e| {
                panic!("file rename failed with rights={rights:?}: {}", zx::Status::err_from_raw(e))
            });
            dir_res.unwrap_or_else(|e| {
                panic!("dir rename failed with rights={rights:?}: {}", zx::Status::err_from_raw(e))
            });

            assert_eq!(read_file(&dir, &format!("dest/{TEST_FILE}")).await, contents);
            let _ = dir
                .open_node::<fio::DirectoryMarker>("dest/subdir", fio::PERM_READABLE, None)
                .await
                .expect("dest/subdir should exist");

            // Move entries back so test assertions do not depend on combination iteration order.
            full_dest
                .rename(TEST_FILE, zx::Event::from(get_token(&full_src).await), TEST_FILE)
                .await
                .expect("rename fidl failed")
                .expect("move file back failed");
            full_dest
                .rename("subdir", zx::Event::from(get_token(&full_src).await), "subdir")
                .await
                .expect("rename fidl failed")
                .expect("move dir back failed");

            // Verify that dst_parent_token only requires PERM_MODIFY_DIRECTORY on the destination.
            src_dir
                .rename(TEST_FILE, zx::Event::from(get_token(&modify_only_dest).await), TEST_FILE)
                .await
                .expect("rename fidl failed")
                .unwrap_or_else(|e| {
                    panic!(
                        "file rename with MODIFY_DIRECTORY-only dst token failed: {}",
                        zx::Status::err_from_raw(e)
                    )
                });
            src_dir
                .rename("subdir", zx::Event::from(get_token(&modify_only_dest).await), "subdir")
                .await
                .expect("rename fidl failed")
                .unwrap_or_else(|e| {
                    panic!(
                        "dir rename with MODIFY_DIRECTORY-only dst token failed: {}",
                        zx::Status::err_from_raw(e)
                    )
                });
            assert_eq!(read_file(&dir, &format!("dest/{TEST_FILE}")).await, contents);
            let _ = dir
                .open_node::<fio::DirectoryMarker>("dest/subdir", fio::PERM_READABLE, None)
                .await
                .expect("dest/subdir should exist");

            full_dest
                .rename(TEST_FILE, zx::Event::from(get_token(&full_src).await), TEST_FILE)
                .await
                .expect("rename fidl failed")
                .expect("move file back failed");
            full_dest
                .rename("subdir", zx::Event::from(get_token(&full_src).await), "subdir")
                .await
                .expect("rename fidl failed")
                .expect("move dir back failed");
        } else {
            assert_eq!(
                file_res.map_err(zx::Status::err_from_raw),
                Err(zx::Status::ACCESS_DENIED),
                "file rename rights={rights:?}"
            );
            assert_eq!(
                dir_res.map_err(zx::Status::err_from_raw),
                Err(zx::Status::ACCESS_DENIED),
                "dir rename rights={rights:?}"
            );
        }
    }
}

#[fuchsia::test]
async fn io2_rename_same_directory() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_modify_directory || !harness.config.supports_get_token {
        return;
    }
    let contents = b"abcdef";
    let mut current_name = "file_0".to_string();
    let dir = harness.get_directory(
        vec![file(&current_name, contents.to_vec())],
        harness.dir_rights.all_flags(),
    );

    let all_rights = Rights::new(fio::RW_STAR_DIR);

    for (i, rights) in all_rights.combinations().into_iter().enumerate() {
        let src_dir =
            dir.open_node::<fio::DirectoryMarker>(".", rights, None).await.expect("open failed");
        let next_name = format!("file_{}", i + 1);
        let res = src_dir
            .rename(&current_name, zx::Event::from(get_token(&dir).await), &next_name)
            .await
            .expect("rename fidl failed");

        if rights.contains(fio::Flags::PERM_MODIFY_DIRECTORY) {
            res.unwrap_or_else(|e| {
                panic!(
                    "same-directory rename failed with rights={rights:?}: {}",
                    zx::Status::err_from_raw(e)
                )
            });
            current_name = next_name;
        } else {
            assert_eq!(
                res.map_err(zx::Status::err_from_raw),
                Err(zx::Status::ACCESS_DENIED),
                "rights={rights:?}"
            );
        }
    }

    assert_eq!(read_file(&dir, &current_name).await, contents);

    // Verify that same-directory rename succeeds when both source and dst_parent_token have only
    // PERM_MODIFY_DIRECTORY.
    let modify_only_dir = dir
        .open_node::<fio::DirectoryMarker>(".", fio::Flags::PERM_MODIFY_DIRECTORY, None)
        .await
        .expect("open modify-only dir failed");
    let final_name = "file_modify_only_dst";
    modify_only_dir
        .rename(&current_name, zx::Event::from(get_token(&modify_only_dir).await), final_name)
        .await
        .expect("rename fidl failed")
        .unwrap_or_else(|e| {
            panic!(
                "same-directory rename with MODIFY_DIRECTORY-only dst token failed: {}",
                zx::Status::err_from_raw(e)
            )
        });
    assert_eq!(read_file(&dir, final_name).await, contents);
}

#[fuchsia::test]
async fn rename_with_slash_in_path_fails() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_modify_directory || !harness.config.supports_get_token {
        return;
    }
    let contents = "abcdef".as_bytes();

    let combinations = harness.dir_rights.combinations_containing(fio::RW_STAR_DIR);
    assert!(!combinations.is_empty());
    for flags in combinations {
        let entries = vec![
            directory("src", vec![file("old.txt", contents.to_vec())]),
            directory("dest", vec![]),
        ];
        let dir = harness.get_directory(entries, harness.dir_rights.all_flags());
        let src_dir = dir.open_node::<fio::DirectoryMarker>("src", flags, None).await.unwrap();
        let dest_dir = dir
            .open_node::<fio::DirectoryMarker>(
                "dest",
                fio::PERM_READABLE | fio::PERM_WRITABLE,
                None,
            )
            .await
            .unwrap();

        // Including a slash in the src or dest path should fail.
        let status = dir
            .rename("src/old.txt", zx::Event::from(get_token(&dest_dir).await), "new.txt")
            .await
            .expect("rename failed");
        assert!(status.is_err());
        assert_eq!(status.err().unwrap(), zx::Status::INVALID_ARGS.into_raw());
        let status = src_dir
            .rename("old.txt", zx::Event::from(get_token(&dest_dir).await), "nested/new.txt")
            .await
            .expect("rename failed");
        assert!(status.is_err());
        assert_eq!(status.err().unwrap(), zx::Status::INVALID_ARGS.into_raw());
    }
}

#[fuchsia::test]
async fn rename_with_invalid_name_fails() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_modify_directory || !harness.config.supports_get_token {
        return;
    }

    let dir = harness.get_directory(vec![file(TEST_FILE, vec![])], harness.dir_rights.all_flags());
    for bad_src in ["", "..", "/", "/a"] {
        let status = dir
            .rename(bad_src, zx::Event::from(get_token(&dir).await), "dest")
            .await
            .expect("rename fidl failed");
        assert_eq!(
            status.expect_err("rename with invalid src succeeded"),
            zx::Status::INVALID_ARGS.into_raw(),
            "src={bad_src:?}"
        );
    }
    // TODO(https://fxbug.dev/598600665): Reconcile C++ VFS (`UNAVAILABLE`) with Rust VFS
    // (`INVALID_ARGS`) and `fuchsia.io/Name` so `src = "."` consistently returns `INVALID_ARGS`.
    let dot_status = dir
        .rename(".", zx::Event::from(get_token(&dir).await), "dest")
        .await
        .expect("rename fidl failed")
        .map_err(zx::Status::err_from_raw);
    assert!(
        matches!(dot_status, Err(zx::Status::INVALID_ARGS | zx::Status::UNAVAILABLE)),
        "src=\".\" returned {dot_status:?}"
    );
    for bad_dst in ["", ".", "..", "/", "/a"] {
        let status = dir
            .rename(TEST_FILE, zx::Event::from(get_token(&dir).await), bad_dst)
            .await
            .expect("rename fidl failed");
        assert_eq!(
            status.expect_err("rename with invalid dst succeeded"),
            zx::Status::INVALID_ARGS.into_raw(),
            "dst={bad_dst:?}"
        );
    }
}

#[fuchsia::test]
async fn rename_with_embedded_nul_fails() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_modify_directory || !harness.config.supports_get_token {
        return;
    }

    let dir = harness.get_directory(vec![file(TEST_FILE, vec![])], harness.dir_rights.all_flags());
    for bad_name in ["\0", "a\0b"] {
        let status = dir
            .rename(bad_name, zx::Event::from(get_token(&dir).await), "dest")
            .await
            .expect("rename fidl failed");
        assert_eq!(
            status.expect_err("rename with embedded NUL src succeeded"),
            zx::Status::INVALID_ARGS.into_raw(),
            "src={bad_name:?}"
        );

        let status = dir
            .rename(TEST_FILE, zx::Event::from(get_token(&dir).await), bad_name)
            .await
            .expect("rename fidl failed");
        assert_eq!(
            status.expect_err("rename with embedded NUL dst succeeded"),
            zx::Status::INVALID_ARGS.into_raw(),
            "dst={bad_name:?}"
        );
    }
}
