// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::sync::Arc;

use diagnostics_assertions::{AnyProperty, assert_data_tree};
use diagnostics_reader::ArchiveReader;
use fidl_fuchsia_buildinfo::{BuildInfo, MAX_STRING_LENGTH, ProviderMarker, ProviderProxy};
use fidl_fuchsia_io as fio;
use fuchsia_component_test::{
    Capability, ChildOptions, DirectoryContents, RealmBuilder, RealmInstance, Ref, Route,
};
use vfs::directory::helper::DirectlyMutable;

const COMPONENT_URL: &str = "#meta/build-info.cm";
const MAX_LEN: usize = MAX_STRING_LENGTH as usize;

async fn spawn_build_info(contents: DirectoryContents) -> (RealmInstance, ProviderProxy) {
    let builder = RealmBuilder::new().await.expect("create realm builder");
    let build_info = builder
        .add_child("build-info", COMPONENT_URL, ChildOptions::new())
        .await
        .expect("add build-info child");
    builder
        .read_only_directory("build-info", vec![&build_info], contents)
        .await
        .expect("route build-info directory");
    builder
        .add_route(
            Route::new()
                .capability(Capability::dictionary("diagnostics"))
                .from(Ref::parent())
                .to(&build_info),
        )
        .await
        .expect("route diagnostics");
    builder
        .add_route(
            Route::new()
                .capability(Capability::protocol::<ProviderMarker>())
                .from(&build_info)
                .to(Ref::parent()),
        )
        .await
        .expect("route Provider");

    let realm = builder.build().await.expect("build realm");
    let provider: ProviderProxy =
        realm.root.connect_to_protocol_at_exposed_dir().expect("connect to Provider");
    (realm, provider)
}

#[fuchsia::test]
async fn populated_fields_trimmed_and_repeated_queries_match() {
    let contents = DirectoryContents::new()
        .add_file("product", b"  minimal\r\n")
        .add_file("board", b"qemu-arm64  \n")
        .add_file("version", b"2026-11-28T00:00:00+00:00 \t\n")
        .add_file("latest-commit-date", b"2026-11-28T00:00:00+00:00\n")
        .add_file("platform_version", b"26.20261128.0.1\n")
        .add_file("product_version", b"product-1.0  \n");
    let (_realm, provider) = spawn_build_info(contents).await;

    let expected = BuildInfo {
        product_config: Some("  minimal".into()),
        board_config: Some("qemu-arm64".into()),
        version: Some("2026-11-28T00:00:00+00:00".into()),
        latest_commit_date: Some("2026-11-28T00:00:00+00:00".into()),
        platform_version: Some("26.20261128.0.1".into()),
        product_version: Some("product-1.0".into()),
        ..Default::default()
    };
    assert_eq!(provider.get_build_info().await.expect("first GetBuildInfo"), expected);
    assert_eq!(provider.get_build_info().await.expect("second GetBuildInfo"), expected);
}

#[fuchsia::test]
async fn empty_and_whitespace_only_files_return_none() {
    let contents = DirectoryContents::new()
        .add_file("product", b"")
        .add_file("board", b"\n")
        .add_file("version", b"  \t\r\n")
        .add_file("latest-commit-date", b"\r\n\n")
        .add_file("platform_version", b"   ")
        .add_file("product_version", b"\t");
    let (_realm, provider) = spawn_build_info(contents).await;

    assert_eq!(provider.get_build_info().await.expect("GetBuildInfo"), BuildInfo::default());
}

#[fuchsia::test]
async fn missing_files_return_none() {
    let (_realm, provider) = spawn_build_info(DirectoryContents::new()).await;

    assert_eq!(provider.get_build_info().await.expect("first GetBuildInfo"), BuildInfo::default());
    assert_eq!(provider.get_build_info().await.expect("second GetBuildInfo"), BuildInfo::default());
}

#[fuchsia::test]
async fn invalid_utf8_and_length_bounds() {
    let mut exact_max = vec![b'a'; MAX_LEN];
    exact_max.push(b'\n');
    let contents = DirectoryContents::new()
        .add_file("product", [0xff, 0xfe, b'\n'])
        .add_file("board", exact_max)
        .add_file("version", vec![b'b'; MAX_LEN + 1])
        .add_file("latest-commit-date", vec![b'c'; 300])
        .add_file("platform_version", "fuchsi\u{00e4}\r\n".as_bytes());
    let (_realm, provider) = spawn_build_info(contents).await;

    let expected = BuildInfo {
        board_config: Some("a".repeat(MAX_LEN)),
        platform_version: Some("fuchsi\u{00e4}".into()),
        ..Default::default()
    };
    assert_eq!(provider.get_build_info().await.expect("GetBuildInfo"), expected);
}

#[fuchsia::test]
async fn caches_presence_and_absence_after_first_query() {
    let dir = vfs::directory::immutable::simple();
    dir.add_entry("product", vfs::file::read_only(b"minimal\n")).expect("add product");

    let builder = RealmBuilder::new().await.expect("create realm builder");
    let build_info = builder
        .add_child("build-info", COMPONENT_URL, ChildOptions::new())
        .await
        .expect("add build-info child");
    let served_dir = Arc::clone(&dir);
    let config_dir = builder
        .add_local_child(
            "config-dir",
            move |handles| {
                let out_dir = vfs::pseudo_directory! {
                    "build-info" => Arc::clone(&served_dir),
                };
                Box::pin(async move {
                    let scope = vfs::ExecutionScope::new();
                    vfs::directory::serve_on(
                        out_dir,
                        fio::PERM_READABLE,
                        scope.clone(),
                        handles.outgoing_dir,
                    );
                    scope.wait().await;
                    Ok(())
                })
            },
            ChildOptions::new(),
        )
        .await
        .expect("add config-dir child");
    builder
        .add_route(
            Route::new()
                .capability(
                    Capability::directory("build-info").path("/build-info").rights(fio::R_STAR_DIR),
                )
                .from(&config_dir)
                .to(&build_info),
        )
        .await
        .expect("route build-info directory");
    builder
        .add_route(
            Route::new()
                .capability(Capability::dictionary("diagnostics"))
                .from(Ref::parent())
                .to(&build_info),
        )
        .await
        .expect("route diagnostics");
    builder
        .add_route(
            Route::new()
                .capability(Capability::protocol::<ProviderMarker>())
                .from(&build_info)
                .to(Ref::parent()),
        )
        .await
        .expect("route Provider");

    let realm = builder.build().await.expect("build realm");
    let provider: ProviderProxy =
        realm.root.connect_to_protocol_at_exposed_dir().expect("connect to Provider");

    let expected = BuildInfo { product_config: Some("minimal".into()), ..Default::default() };
    assert_eq!(provider.get_build_info().await.expect("first GetBuildInfo"), expected);

    // Mutate the backing directory after the first query: remove an existing file
    // and add a previously missing one. Both presence and absence must stay cached.
    dir.remove_entry("product", false).expect("remove product");
    dir.add_entry("board", vfs::file::read_only(b"added-later\n")).expect("add board");

    assert_eq!(provider.get_build_info().await.expect("second GetBuildInfo"), expected);
}

#[fuchsia::test]
async fn publishes_inspect_health_ok() {
    let (realm, provider) = spawn_build_info(DirectoryContents::new()).await;
    let _ = provider.get_build_info().await.expect("GetBuildInfo");

    let selector = format!("realm_builder\\:{}/build-info:root", realm.root.child_name());
    let data = ArchiveReader::inspect()
        .add_selector(selector)
        .with_minimum_schema_count(1)
        .snapshot()
        .await
        .expect("read inspect snapshot");
    assert_eq!(data.len(), 1);
    let hierarchy = data[0].payload.as_ref().expect("inspect payload");
    assert_data_tree!(hierarchy, root: {
        "fuchsia.inspect.Health": {
            start_timestamp_nanos: AnyProperty,
            status: "OK",
        }
    });
}
