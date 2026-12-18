// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_io as fio;
use io_conformance_util::test_harness::TestHarness;
use io_conformance_util::*;

async fn seek(
    file: &fio::FileProxy,
    origin: fio::SeekOrigin,
    offset: i64,
) -> Result<u64, zx::Status> {
    file.seek(origin, offset).await.expect("seek FIDL failed").map_err(zx::Status::err_from_raw)
}

// Seeks into `(i64::MAX, u64::MAX]`, where servers may either accept the seek (moving the offset
// to `expected`) or reject it with `INVALID_ARGS` (leaving the offset at `prior`). Returns `true`
// if the server accepted the seek.
async fn try_seek_above_i64_max(
    file: &fio::FileProxy,
    origin: fio::SeekOrigin,
    offset: i64,
    expected: u64,
    prior: u64,
) -> bool {
    match seek(file, origin, offset).await {
        Ok(pos) => {
            assert_eq!(pos, expected);
            assert_eq!(seek(file, fio::SeekOrigin::Current, 0).await, Ok(expected));
            true
        }
        Err(status) => {
            assert_eq!(status, zx::Status::INVALID_ARGS);
            assert_eq!(seek(file, fio::SeekOrigin::Current, 0).await, Ok(prior));
            false
        }
    }
}

#[fuchsia::test]
async fn file_seek_with_sufficient_rights() {
    let harness = TestHarness::new().await;
    let dir = harness.get_directory(vec![file(TEST_FILE, vec![])], harness.dir_rights.all_flags());

    for flags in harness.file_rights.combinations() {
        if !flags.intersects(fio::Flags::PERM_READ_BYTES | fio::Flags::PERM_WRITE_BYTES) {
            continue;
        }
        let file =
            dir.open_node::<fio::FileMarker>(TEST_FILE, flags, None).await.expect("open failed");
        assert_eq!(seek(&file, fio::SeekOrigin::Start, 0).await, Ok(0));
    }
}

#[fuchsia::test]
async fn file_seek_with_insufficient_rights() {
    let harness = TestHarness::new().await;
    let dir = harness.get_directory(vec![file(TEST_FILE, vec![])], harness.dir_rights.all_flags());

    for flags in
        harness.file_rights.combinations_without(fio::Rights::READ_BYTES | fio::Rights::WRITE_BYTES)
    {
        let file =
            dir.open_node::<fio::FileMarker>(TEST_FILE, flags, None).await.expect("open failed");
        for origin in [fio::SeekOrigin::Start, fio::SeekOrigin::Current, fio::SeekOrigin::End] {
            assert_eq!(seek(&file, origin, 0).await, Err(zx::Status::BAD_HANDLE));
        }
    }
}

#[fuchsia::test]
async fn file_seek_start_current_end() {
    let harness = TestHarness::new().await;
    let contents = b"0123456789".to_vec();
    let dir =
        harness.get_directory(vec![file(TEST_FILE, contents)], harness.dir_rights.all_flags());
    let file = dir
        .open_node::<fio::FileMarker>(TEST_FILE, fio::PERM_READABLE, None)
        .await
        .expect("open failed");

    assert_eq!(seek(&file, fio::SeekOrigin::Current, 0).await, Ok(0));
    assert_eq!(seek(&file, fio::SeekOrigin::Start, 4).await, Ok(4));
    let data = file
        .read(2)
        .await
        .expect("read FIDL failed")
        .map_err(zx::Status::err_from_raw)
        .expect("read failed");
    assert_eq!(data, b"45");

    assert_eq!(seek(&file, fio::SeekOrigin::Current, -3).await, Ok(3));
    assert_eq!(seek(&file, fio::SeekOrigin::Current, 5).await, Ok(8));
    assert_eq!(seek(&file, fio::SeekOrigin::End, 0).await, Ok(10));
    assert_eq!(seek(&file, fio::SeekOrigin::End, -4).await, Ok(6));
    let data = file
        .read(4)
        .await
        .expect("read FIDL failed")
        .map_err(zx::Status::err_from_raw)
        .expect("read failed");
    assert_eq!(data, b"6789");
}

#[fuchsia::test]
async fn file_seek_past_end() {
    let harness = TestHarness::new().await;
    let contents = b"hello".to_vec();
    let len = contents.len() as u64;
    let dir =
        harness.get_directory(vec![file(TEST_FILE, contents)], harness.dir_rights.all_flags());
    let file = dir
        .open_node::<fio::FileMarker>(TEST_FILE, fio::PERM_READABLE, None)
        .await
        .expect("open failed");

    assert_eq!(seek(&file, fio::SeekOrigin::Start, (len + 10) as i64).await, Ok(len + 10));
    let data = file
        .read(1)
        .await
        .expect("read FIDL failed")
        .map_err(zx::Status::err_from_raw)
        .expect("read failed");
    assert!(data.is_empty());

    assert_eq!(seek(&file, fio::SeekOrigin::Current, 5).await, Ok(len + 15));
    assert_eq!(seek(&file, fio::SeekOrigin::End, 20).await, Ok(len + 20));

    // Seeking past the end of the file must not change the file size.
    assert_eq!(seek(&file, fio::SeekOrigin::End, 0).await, Ok(len));
}

#[fuchsia::test]
async fn file_seek_negative_fails_without_moving_offset() {
    let harness = TestHarness::new().await;
    let contents = b"hello".to_vec();
    let dir =
        harness.get_directory(vec![file(TEST_FILE, contents)], harness.dir_rights.all_flags());
    let file = dir
        .open_node::<fio::FileMarker>(TEST_FILE, fio::PERM_READABLE, None)
        .await
        .expect("open failed");

    assert_eq!(seek(&file, fio::SeekOrigin::Start, 3).await, Ok(3));

    for (origin, offset) in [
        (fio::SeekOrigin::Start, -1),
        (fio::SeekOrigin::Start, i64::MIN),
        (fio::SeekOrigin::Current, -4),
        (fio::SeekOrigin::Current, i64::MIN),
        (fio::SeekOrigin::End, -6),
        (fio::SeekOrigin::End, i64::MIN),
    ] {
        assert_eq!(seek(&file, origin, offset).await, Err(zx::Status::INVALID_ARGS));
        assert_eq!(seek(&file, fio::SeekOrigin::Current, 0).await, Ok(3));
    }
}

#[fuchsia::test]
async fn file_seek_upper_bound() {
    let harness = TestHarness::new().await;
    let contents = b"hello".to_vec();
    let len = contents.len() as u64;
    let dir =
        harness.get_directory(vec![file(TEST_FILE, contents)], harness.dir_rights.all_flags());
    let file = dir
        .open_node::<fio::FileMarker>(TEST_FILE, fio::PERM_READABLE, None)
        .await
        .expect("open failed");

    // Servers must accept resulting offsets up to at least i64::MAX across all origins.
    assert_eq!(seek(&file, fio::SeekOrigin::Start, i64::MAX).await, Ok(i64::MAX as u64));

    assert_eq!(seek(&file, fio::SeekOrigin::Start, 1).await, Ok(1));
    assert_eq!(seek(&file, fio::SeekOrigin::Current, i64::MAX - 1).await, Ok(i64::MAX as u64));

    assert_eq!(seek(&file, fio::SeekOrigin::Start, 0).await, Ok(0));
    assert_eq!(seek(&file, fio::SeekOrigin::End, i64::MAX - len as i64).await, Ok(i64::MAX as u64));

    // Offsets in (i64::MAX, u64::MAX] may either succeed or fail with INVALID_ARGS while leaving
    // the seek offset unchanged.
    let above_i64_max = i64::MAX as u64 + 1;
    if try_seek_above_i64_max(&file, fio::SeekOrigin::Current, 1, above_i64_max, i64::MAX as u64)
        .await
        && try_seek_above_i64_max(
            &file,
            fio::SeekOrigin::Current,
            i64::MAX,
            u64::MAX,
            above_i64_max,
        )
        .await
    {
        assert_eq!(seek(&file, fio::SeekOrigin::Current, 1).await, Err(zx::Status::INVALID_ARGS));
        assert_eq!(seek(&file, fio::SeekOrigin::Current, 0).await, Ok(u64::MAX));
        assert_eq!(seek(&file, fio::SeekOrigin::Current, i64::MIN).await, Ok(i64::MAX as u64));
    }

    assert_eq!(seek(&file, fio::SeekOrigin::Start, 2).await, Ok(2));
    try_seek_above_i64_max(&file, fio::SeekOrigin::End, i64::MAX, len + i64::MAX as u64, 2).await;
}
