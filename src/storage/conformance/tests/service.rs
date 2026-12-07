// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use fidl::endpoints::{DiscoverableProtocolMarker as _, create_proxy};
use fidl_test_placeholders::EchoMarker;

use assert_matches::assert_matches;
use fidl_fuchsia_io as fio;
use futures::TryFutureExt;
use io_conformance_util::test_harness::TestHarness;
use io_conformance_util::{DirectoryProxyExt as _, remote_directory};
use zx::Status;

const TEST_STRING: &'static str = "Hello, world!";

async fn open_echo_expect_error(
    dir: &fio::DirectoryProxy,
    path: &str,
    flags: fio::Flags,
) -> Status {
    let (echo_proxy, echo_server) = create_proxy::<EchoMarker>();
    dir.open(path, flags, &Default::default(), echo_server.into_channel())
        .expect("open service failed");

    echo_proxy
        .echo_string(Some(TEST_STRING))
        .map_err(|e| {
            if let fidl::Error::ClientChannelClosed { epitaph, .. } = e {
                match epitaph.into() {
                    Err(s) => s,
                    Ok(()) => Status::PEER_CLOSED,
                }
            } else {
                panic!("Unhandled FIDL error: {:?}", e);
            }
        })
        .await
        .expect_err("echo_string unexpectedly succeeded")
}

/// Opening a service node with [`fio::Flags::PROTOCOL_SERVICE`] should connect the channel to the
/// service.
#[fuchsia::test]
async fn open_service() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_services {
        return;
    }
    let svc_dir = harness.open_service_directory().await;

    let (echo_proxy, echo_server) = create_proxy::<EchoMarker>();
    svc_dir
        .open(
            EchoMarker::PROTOCOL_NAME,
            fio::Flags::PROTOCOL_SERVICE,
            &Default::default(),
            echo_server.into_channel(),
        )
        .expect("open service failed");
    let echo_response =
        echo_proxy.echo_string(Some(TEST_STRING)).await.expect("echo_string failed");
    assert_eq!(echo_response.expect("missing echo response"), TEST_STRING);
}

/// Opening a service node without specifying [`fio::Flags::PROTOCOL_SERVICE`] or
/// [`fio::Flags::PROTOCOL_NODE`] must fail with `ZX_ERR_WRONG_TYPE`.
#[fuchsia::test]
async fn open_service_without_protocol_flag_fails() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_services {
        return;
    }
    let svc_dir = harness.open_service_directory().await;

    for flags in [fio::Flags::empty(), fio::Flags::PERM_GET_ATTRIBUTES] {
        let status = open_echo_expect_error(&svc_dir, EchoMarker::PROTOCOL_NAME, flags).await;
        assert_eq!(status, Status::WRONG_TYPE);
    }
}

/// Opening a service node with [`fio::Flags::PROTOCOL_SERVICE`] on a directory connection without
/// [`fio::Rights::CONNECT`] must fail with `ZX_ERR_ACCESS_DENIED`, while opening it as a node with
/// [`fio::Flags::PROTOCOL_NODE`] must still succeed.
#[fuchsia::test]
async fn open_service_without_connect_rights_fails() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_services {
        return;
    }
    let svc_dir = harness.open_service_directory().await;

    // Open a restricted directory connection to "." without CONNECT rights.
    let (restricted_dir, server) = create_proxy::<fio::DirectoryMarker>();
    svc_dir
        .open(
            ".",
            fio::Flags::PROTOCOL_DIRECTORY
                | fio::Flags::PERM_TRAVERSE
                | fio::Flags::PERM_GET_ATTRIBUTES,
            &Default::default(),
            server.into_channel(),
        )
        .expect("open directory failed");

    let status = open_echo_expect_error(
        &restricted_dir,
        EchoMarker::PROTOCOL_NAME,
        fio::Flags::PROTOCOL_SERVICE,
    )
    .await;
    assert_eq!(status, Status::ACCESS_DENIED);

    // Omitting protocol flags must also fail rather than bypassing the CONNECT check.
    let status =
        open_echo_expect_error(&restricted_dir, EchoMarker::PROTOCOL_NAME, fio::Flags::empty())
            .await;
    assert_eq!(status, Status::WRONG_TYPE);

    // Opening the service as a node with PROTOCOL_NODE does not require CONNECT.
    let (node_proxy, representation) = restricted_dir
        .open_node_repr::<fio::NodeMarker>(
            EchoMarker::PROTOCOL_NAME,
            fio::Flags::PROTOCOL_NODE
                | fio::Flags::PROTOCOL_SERVICE
                | fio::Flags::PERM_GET_ATTRIBUTES
                | fio::Flags::FLAG_SEND_REPRESENTATION,
            None,
        )
        .await
        .expect("open service as node without CONNECT failed");
    assert_matches!(representation, fio::Representation::Node(_));
    let (_, attrs) = node_proxy
        .get_attributes(fio::NodeAttributesQuery::PROTOCOLS)
        .await
        .expect("transport error")
        .expect("get_attributes failed");
    assert_eq!(attrs.protocols.expect("missing protocols attr"), fio::NodeProtocolKinds::CONNECTOR);
}

/// Connecting to a service across a remote directory mount must enforce [`fio::Rights::CONNECT`] on
/// the parent directory connection.
#[fuchsia::test]
async fn open_remote_service_respects_connect_rights() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_services || !harness.config.supports_remote_dir {
        return;
    }

    let remote_name = "remote_svc";
    let remote_path = format!("{remote_name}/{}", EchoMarker::PROTOCOL_NAME);

    // Mount a service directory (which itself has CONNECT) under a parent directory without
    // CONNECT.
    let svc_dir = harness.open_service_directory().await;
    let restricted_root = harness.get_directory(
        vec![remote_directory(remote_name, svc_dir)],
        fio::Flags::PROTOCOL_DIRECTORY
            | fio::Flags::PERM_TRAVERSE
            | fio::Flags::PERM_GET_ATTRIBUTES,
    );

    let status =
        open_echo_expect_error(&restricted_root, &remote_path, fio::Flags::PROTOCOL_SERVICE).await;
    assert_eq!(status, Status::ACCESS_DENIED);

    let status = open_echo_expect_error(&restricted_root, &remote_path, fio::Flags::empty()).await;
    assert_eq!(status, Status::WRONG_TYPE);

    // Opening the remote service as a node without CONNECT must still succeed.
    let (_, representation) = restricted_root
        .open_node_repr::<fio::NodeMarker>(
            &remote_path,
            fio::Flags::PROTOCOL_NODE
                | fio::Flags::PROTOCOL_SERVICE
                | fio::Flags::PERM_GET_ATTRIBUTES
                | fio::Flags::FLAG_SEND_REPRESENTATION,
            None,
        )
        .await
        .expect("open remote service as node without CONNECT failed");
    assert_matches!(representation, fio::Representation::Node(_));

    // With CONNECT on the parent directory, connecting across the remote mount must succeed.
    let svc_dir = harness.open_service_directory().await;
    let root_with_connect = harness.get_directory(
        vec![remote_directory(remote_name, svc_dir)],
        fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PERM_TRAVERSE | fio::Flags::PERM_CONNECT,
    );
    let (echo_proxy, echo_server) = create_proxy::<EchoMarker>();
    root_with_connect
        .open(
            &remote_path,
            fio::Flags::PROTOCOL_SERVICE,
            &Default::default(),
            echo_server.into_channel(),
        )
        .expect("open remote service with CONNECT failed");
    let echo_response =
        echo_proxy.echo_string(Some(TEST_STRING)).await.expect("remote echo_string failed");
    assert_eq!(echo_response.expect("missing remote echo response"), TEST_STRING);

    // Specifying extra flags with PROTOCOL_SERVICE must fail with INVALID_ARGS across a remote
    // mount.
    for extra_flags in [
        fio::Flags::from_bits_retain(1 << 63),
        fio::Flags::PERM_INHERIT_WRITE,
        fio::Flags::PERM_INHERIT_EXECUTE,
    ] {
        let status = open_echo_expect_error(
            &root_with_connect,
            &remote_path,
            fio::Flags::PROTOCOL_SERVICE | extra_flags,
        )
        .await;
        assert_eq!(status, Status::INVALID_ARGS);
    }
}

/// Opening a service node with [`fio::Flags::PROTOCOL_NODE`] should open the underlying node.
#[fuchsia::test]
async fn open_service_as_node() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_services {
        return;
    }
    let svc_dir = harness.open_service_directory().await;

    for flags in [
        fio::Flags::PROTOCOL_NODE,
        fio::Flags::PROTOCOL_NODE | fio::Flags::PROTOCOL_SERVICE,
        // As long as PROTOCOL_SERVICE is specified with PROTOCOL_NODE, the request should succeed.
        fio::Flags::PROTOCOL_NODE | fio::Flags::PROTOCOL_SERVICE | fio::Flags::PROTOCOL_FILE,
    ] {
        let (proxy, representation) = svc_dir
            .open_node_repr::<fio::NodeMarker>(
                EchoMarker::PROTOCOL_NAME,
                flags | fio::Flags::PERM_GET_ATTRIBUTES | fio::Flags::FLAG_SEND_REPRESENTATION,
                None,
            )
            .await
            .unwrap();
        assert_matches!(representation, fio::Representation::Node(_));
        let (_, attrs) = proxy
            .get_attributes(fio::NodeAttributesQuery::PROTOCOLS)
            .await
            .expect("transport error")
            .expect("get attributes");
        assert_eq!(attrs.protocols.unwrap(), fio::NodeProtocolKinds::CONNECTOR);
    }
}

/// Opening a service node with the wrong protocol should yield the expected error.
#[fuchsia::test]
async fn open_service_with_wrong_protocol() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_services {
        return;
    }
    let svc_dir = harness.open_service_directory().await;

    for (flags, expected_error) in [
        (fio::Flags::PROTOCOL_DIRECTORY, Status::NOT_DIR),
        // When both PROTOCOL_DIRECTORY and PROTOCOL_FILE are specified, directory takes precedence.
        (fio::Flags::PROTOCOL_DIRECTORY | fio::Flags::PROTOCOL_FILE, Status::NOT_DIR),
        (fio::Flags::PROTOCOL_FILE, Status::NOT_FILE),
        (fio::Flags::PROTOCOL_SYMLINK, Status::WRONG_TYPE),
    ] {
        let status = svc_dir
            .open_node::<fio::NodeMarker>(
                EchoMarker::PROTOCOL_NAME,
                flags | fio::Flags::PERM_GET_ATTRIBUTES,
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(status, expected_error);
    }
}

#[fuchsia::test]
async fn open_service_with_other_flags_should_fail() {
    let harness = TestHarness::new().await;
    if !harness.config.supports_services {
        return;
    }
    let svc_dir = harness.open_service_directory().await;

    // No need to test for all flag possibilities; just test some flags.
    for (flags, expected_error) in [
        (fio::Flags::PERM_READ_BYTES, Status::INVALID_ARGS),
        (fio::Flags::PERM_TRAVERSE, Status::INVALID_ARGS),
        (fio::Flags::FLAG_SEND_REPRESENTATION, Status::INVALID_ARGS),
        (fio::Flags::PERM_GET_ATTRIBUTES, Status::INVALID_ARGS),
        (fio::Flags::PERM_INHERIT_WRITE, Status::INVALID_ARGS),
        (fio::Flags::PERM_INHERIT_EXECUTE, Status::INVALID_ARGS),
        (fio::Flags::PROTOCOL_DIRECTORY, Status::INVALID_ARGS),
        (fio::Flags::PROTOCOL_FILE, Status::INVALID_ARGS),
        (fio::Flags::from_bits_retain(1 << 63), Status::INVALID_ARGS),
    ] {
        let echo_response_status = open_echo_expect_error(
            &svc_dir,
            EchoMarker::PROTOCOL_NAME,
            fio::Flags::PROTOCOL_SERVICE | flags,
        )
        .await;
        assert_eq!(echo_response_status, expected_error);
    }

    // Specifying PERM_INHERIT_* with PROTOCOL_SERVICE must also fail with INVALID_ARGS on a
    // read-only directory.
    let (ro_svc_dir, server) = create_proxy::<fio::DirectoryMarker>();
    svc_dir
        .open(
            ".",
            fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
            &Default::default(),
            server.into_channel(),
        )
        .expect("open read-only service directory failed");
    for extra_flags in [fio::Flags::PERM_INHERIT_WRITE, fio::Flags::PERM_INHERIT_EXECUTE] {
        let status = open_echo_expect_error(
            &ro_svc_dir,
            EchoMarker::PROTOCOL_NAME,
            fio::Flags::PROTOCOL_SERVICE | extra_flags,
        )
        .await;
        assert_eq!(status, Status::INVALID_ARGS);
    }
}
