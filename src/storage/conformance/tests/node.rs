// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use assert_matches::assert_matches;
use fidl::endpoints::create_proxy;
use fidl_fuchsia_io as fio;
use io_conformance_util::test_harness::TestHarness;
use io_conformance_util::*;

#[fuchsia::test]
async fn test_open_node_on_directory() {
    let harness = TestHarness::new().await;
    let dir = harness.get_directory(vec![], harness.dir_rights.all_flags());

    let (_proxy, on_representation) = dir
        .open_node_repr::<fio::NodeMarker>(
            ".",
            fio::Flags::FLAG_SEND_REPRESENTATION | fio::Flags::PROTOCOL_NODE,
            None,
        )
        .await
        .unwrap();
    assert_matches!(on_representation, fio::Representation::Node(fio::NodeInfo { .. }));

    // If other protocol types are specified, the target must match at least one.
    let error: zx::Status = dir
        .open_node::<fio::NodeMarker>(
            ".",
            fio::Flags::PROTOCOL_NODE | fio::Flags::PROTOCOL_FILE,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(error, zx::Status::NOT_FILE);
}

#[fuchsia::test]
async fn test_open_node_on_file() {
    let harness = TestHarness::new().await;

    let entries = vec![file("file", vec![])];
    let dir = harness.get_directory(entries, harness.dir_rights.all_flags());

    let (_proxy, representation) = dir
        .open_node_repr::<fio::NodeMarker>(
            "file",
            fio::Flags::FLAG_SEND_REPRESENTATION | fio::Flags::PROTOCOL_NODE,
            None,
        )
        .await
        .unwrap();
    assert_matches!(representation, fio::Representation::Node(fio::NodeInfo { .. }));

    // If other protocol types are specified, the target must match at least one.
    let error: zx::Status = dir
        .open_node::<fio::NodeMarker>(
            "file",
            fio::Flags::PROTOCOL_NODE | fio::Flags::PROTOCOL_DIRECTORY,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(error, zx::Status::NOT_DIR);

    let error: zx::Status = dir
        .open_node::<fio::NodeMarker>(
            "file",
            fio::Flags::PROTOCOL_NODE | fio::Flags::PROTOCOL_SYMLINK,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(error, zx::Status::WRONG_TYPE);
}

#[fuchsia::test]
async fn test_set_flags_on_node() {
    let harness = TestHarness::new().await;
    let entries = vec![file("file", vec![])];
    let dir = harness.get_directory(entries, harness.dir_rights.all_flags());
    let proxy =
        dir.open_node::<fio::NodeMarker>("file", fio::Flags::PROTOCOL_NODE, None).await.unwrap();
    assert_eq!(
        zx::Status::ok(
            proxy.set_flags(fio::Flags::FILE_APPEND).await.expect("set_flags failed").unwrap_err()
        ),
        Err(zx::Status::NOT_SUPPORTED)
    );
}

#[fuchsia::test]
async fn test_open_node_with_attributes() {
    let harness = TestHarness::new().await;
    let dir = harness.get_directory(vec![], harness.dir_rights.all_flags());

    let (_proxy, representation) = dir
        .open_node_repr::<fio::NodeMarker>(
            ".",
            fio::Flags::FLAG_SEND_REPRESENTATION | fio::Flags::PROTOCOL_NODE,
            Some(fio::Options {
                attributes: Some(
                    fio::NodeAttributesQuery::PROTOCOLS | fio::NodeAttributesQuery::ABILITIES,
                ),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    assert_matches!(representation,
        fio::Representation::Node(fio::NodeInfo {
            attributes: Some(fio::NodeAttributes2 { mutable_attributes, immutable_attributes }),
            ..
        })
        if mutable_attributes == fio::MutableNodeAttributes::default()
            && immutable_attributes
                == fio::ImmutableNodeAttributes {
                    protocols: Some(fio::NodeProtocolKinds::DIRECTORY),
                    abilities: Some(harness.supported_dir_abilities()),
                    ..Default::default()
                }
    );
}

#[fuchsia::test]
async fn unlink_node_keeps_node_around() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_modify_directory || !harness.config.supports_mutable_file {
        return;
    }
    let entries = vec![file("file", vec![])];
    let dir = harness.get_directory(entries, harness.dir_rights.all_flags());

    {
        let file = dir
            .open_node::<fio::FileMarker>(
                "file",
                fio::Flags::PROTOCOL_FILE | fio::Flags::PERM_WRITE_BYTES,
                None,
            )
            .await
            .unwrap();
        let _: u64 = file
            .write_at(b"hello", 0)
            .await
            .expect("write_at failed")
            .map_err(zx::Status::err_from_raw)
            .expect("write_at error");
        file.close().await.expect("close fidl failed").map_err(zx::Status::err_from_raw).unwrap();
    }

    let (proxy, on_representation) = dir
        .open_node_repr::<fio::NodeMarker>(
            "file",
            fio::Flags::FLAG_SEND_REPRESENTATION
                | fio::Flags::PROTOCOL_NODE
                | fio::Flags::PERM_GET_ATTRIBUTES,
            None,
        )
        .await
        .unwrap();
    assert_matches!(on_representation, fio::Representation::Node(fio::NodeInfo { .. }));

    let (clone_proxy, clone_server) = create_proxy::<fio::NodeMarker>();
    proxy.clone(clone_server.into_channel().into()).expect("clone failed");

    let query = fio::NodeAttributesQuery::ID
        | fio::NodeAttributesQuery::CONTENT_SIZE
        | fio::NodeAttributesQuery::STORAGE_SIZE
        | fio::NodeAttributesQuery::LINK_COUNT;
    let (_mutable, immutable) = proxy
        .get_attributes(query)
        .await
        .expect("get_attributes fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_attributes failed");
    let node_id = immutable.id.expect("id missing");
    assert_eq!(immutable.content_size, Some(5));
    assert_eq!(immutable.link_count, Some(1));
    let storage_size = immutable.storage_size.expect("storage_size missing");
    assert!(storage_size > 0);

    dir.unlink("file", &fio::UnlinkOptions::default())
        .await
        .expect("unlink fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("unlink failed");

    assert_eq!(
        dir.open_node::<fio::NodeMarker>("file", fio::Flags::PROTOCOL_NODE, None)
            .await
            .unwrap_err(),
        zx::Status::NOT_FOUND
    );

    // Make sure the opened node is still valid after unlinking.
    let (_mutable, immutable) = proxy
        .get_attributes(query)
        .await
        .expect("get_attributes fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_attributes failed");
    assert_eq!(immutable.id, Some(node_id));
    assert_eq!(immutable.content_size, Some(5));
    assert_eq!(immutable.link_count, Some(0));
    // Storage size should not change since the data should still be around. The exact storage size
    // depends on the implementation.
    assert_eq!(immutable.storage_size, Some(storage_size));

    // Closing the original connection should leave the unlinked node valid via the cloned handle.
    proxy.close().await.expect("close fidl failed").map_err(zx::Status::err_from_raw).unwrap();
    let (_mutable, immutable) = clone_proxy
        .get_attributes(query)
        .await
        .expect("get_attributes fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_attributes failed");
    assert_eq!(immutable.id, Some(node_id));
    assert_eq!(immutable.content_size, Some(5));
    assert_eq!(immutable.link_count, Some(0));
    assert_eq!(immutable.storage_size, Some(storage_size));
    clone_proxy
        .close()
        .await
        .expect("close fidl failed")
        .map_err(zx::Status::err_from_raw)
        .unwrap();
}

#[fuchsia::test]
async fn unlink_directory_node_keeps_node_around() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_modify_directory {
        return;
    }
    let entries = vec![directory("sub", vec![])];
    let dir = harness.get_directory(entries, harness.dir_rights.all_flags());

    let (proxy, on_representation) = dir
        .open_node_repr::<fio::NodeMarker>(
            "sub",
            fio::Flags::FLAG_SEND_REPRESENTATION
                | fio::Flags::PROTOCOL_NODE
                | fio::Flags::PERM_GET_ATTRIBUTES,
            None,
        )
        .await
        .unwrap();
    assert_matches!(on_representation, fio::Representation::Node(fio::NodeInfo { .. }));

    let query = fio::NodeAttributesQuery::ID | fio::NodeAttributesQuery::PROTOCOLS;
    let (_mutable, immutable) = proxy
        .get_attributes(query)
        .await
        .expect("get_attributes fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_attributes failed");
    let node_id = immutable.id.expect("id missing");
    assert_eq!(immutable.protocols, Some(fio::NodeProtocolKinds::DIRECTORY));

    dir.unlink(
        "sub",
        &fio::UnlinkOptions {
            flags: Some(fio::UnlinkFlags::MUST_BE_DIRECTORY),
            ..Default::default()
        },
    )
    .await
    .expect("unlink fidl failed")
    .map_err(zx::Status::err_from_raw)
    .expect("unlink failed");

    assert_eq!(
        dir.open_node::<fio::NodeMarker>("sub", fio::Flags::PROTOCOL_NODE, None).await.unwrap_err(),
        zx::Status::NOT_FOUND
    );

    let (_mutable, immutable) = proxy
        .get_attributes(query)
        .await
        .expect("get_attributes fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_attributes failed");
    assert_eq!(immutable.id, Some(node_id));
    assert_eq!(immutable.protocols, Some(fio::NodeProtocolKinds::DIRECTORY));
    proxy.close().await.expect("close fidl failed").map_err(zx::Status::err_from_raw).unwrap();
}

#[fuchsia::test]
async fn unlink_symlink_node_keeps_node_around() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_modify_directory || !harness.config.supports_symlinks {
        return;
    }
    let entries = vec![symlink(TEST_SYMLINK, TEST_SYMLINK_TARGET)];
    let dir = harness.get_directory(entries, harness.dir_rights.all_flags());

    let (proxy, on_representation) = dir
        .open_node_repr::<fio::NodeMarker>(
            TEST_SYMLINK,
            fio::Flags::FLAG_SEND_REPRESENTATION
                | fio::Flags::PROTOCOL_NODE
                | fio::Flags::PERM_GET_ATTRIBUTES,
            None,
        )
        .await
        .unwrap();
    assert_matches!(on_representation, fio::Representation::Node(fio::NodeInfo { .. }));

    let query = fio::NodeAttributesQuery::ID
        | fio::NodeAttributesQuery::PROTOCOLS
        | fio::NodeAttributesQuery::LINK_COUNT;
    let (_mutable, immutable) = proxy
        .get_attributes(query)
        .await
        .expect("get_attributes fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_attributes failed");
    let node_id = immutable.id.expect("id missing");
    assert_eq!(immutable.protocols, Some(fio::NodeProtocolKinds::SYMLINK));
    assert_eq!(immutable.link_count, Some(1));

    dir.unlink(TEST_SYMLINK, &fio::UnlinkOptions::default())
        .await
        .expect("unlink fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("unlink failed");

    assert_eq!(
        dir.open_node::<fio::NodeMarker>(TEST_SYMLINK, fio::Flags::PROTOCOL_NODE, None)
            .await
            .unwrap_err(),
        zx::Status::NOT_FOUND
    );

    let (_mutable, immutable) = proxy
        .get_attributes(query)
        .await
        .expect("get_attributes fidl failed")
        .map_err(zx::Status::err_from_raw)
        .expect("get_attributes failed");
    assert_eq!(immutable.id, Some(node_id));
    assert_eq!(immutable.protocols, Some(fio::NodeProtocolKinds::SYMLINK));
    assert_eq!(immutable.link_count, Some(0));
    proxy.close().await.expect("close fidl failed").map_err(zx::Status::err_from_raw).unwrap();
}
