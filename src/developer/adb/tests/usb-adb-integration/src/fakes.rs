// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Local components that stand in for the system services the adb service components use.

use anyhow::Context as _;
use fidl::endpoints::ServerEnd;
use fidl_fuchsia_component as fcomponent;
use fidl_fuchsia_component_runner as fcrunner;
use fidl_fuchsia_developer_console as fconsole;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_sys2 as fsys;
use fuchsia_async as fasync;
use fuchsia_component::server::ServiceFs;
use fuchsia_component_test::LocalComponentHandles;
use futures::{AsyncWriteExt as _, FutureExt as _, StreamExt as _, TryStreamExt as _};
use log::warn;
use mock_reboot::MockRebootService;
use std::sync::Arc;

pub const LIFECYCLE_CONTROLLER_ROOT: &str = "fuchsia.sys2.LifecycleController.root";
pub const REALM_QUERY_ROOT: &str = "fuchsia.sys2.RealmQuery.root";
const ADB_PACKAGE_PREFIX: &str = "fuchsia-pkg://fuchsia.com/adb";

/// Serves fakes for `adb` and the protocols that the adb shell, file sync and reboot services use:
/// - `fuchsia.component.Realm` strips `fuchsia-pkg://fuchsia.com/adb` from child URLs so `adb`
///   resolves its service components from this test package, and forwards to the test realm.
/// - `fuchsia.developer.console.Launcher` runs `echo <text>` by writing `<text>\n` to the shell
///   socket.
/// - `fuchsia.sys2.LifecycleController.root` resolves any moniker.
/// - `fuchsia.sys2.RealmQuery.root` returns `file_sync_dir` as the `/data` directory of any
///   component.
/// - `fuchsia.hardware.power.statecontrol.Admin` delegates to `reboot_service`.
pub async fn run_fake_services(
    handles: LocalComponentHandles,
    reboot_service: Arc<MockRebootService>,
    file_sync_dir: String,
) -> anyhow::Result<()> {
    let realm = handles.connect_to_protocol::<fcomponent::RealmProxy>()?;
    let mut fs = ServiceFs::new();
    fs.dir("svc")
        .add_fidl_service(move |stream| serve_realm(stream, realm.clone()).boxed())
        .add_fidl_service(|stream| serve_console(stream).boxed())
        .add_fidl_service_at(LIFECYCLE_CONTROLLER_ROOT, |stream| serve_lifecycle(stream).boxed())
        .add_fidl_service_at(REALM_QUERY_ROOT, move |stream| {
            serve_realm_query(stream, file_sync_dir.clone()).boxed()
        })
        .add_fidl_service(move |stream| {
            Arc::clone(&reboot_service).run_reboot_service(stream).boxed()
        });
    fs.serve_connection(handles.outgoing_dir)?;
    fs.for_each_concurrent(None, |fut| async move {
        if let Err(e) = fut.await {
            warn!("Fake service failed: {e:#}");
        }
    })
    .await;
    Ok(())
}

async fn serve_realm(
    mut stream: fcomponent::RealmRequestStream,
    realm: fcomponent::RealmProxy,
) -> anyhow::Result<()> {
    while let Some(request) = stream.try_next().await? {
        match request {
            fcomponent::RealmRequest::CreateChild { collection, mut decl, args, responder } => {
                if let Some(url) = decl.url.as_mut()
                    && let Some(relative) = url.strip_prefix(ADB_PACKAGE_PREFIX)
                {
                    *url = relative.to_string();
                }
                let result = realm.create_child(&collection, &decl, args).await?;
                responder.send(result)?;
            }
            fcomponent::RealmRequest::OpenExposedDir { child, exposed_dir, responder } => {
                let result = realm.open_exposed_dir(&child, exposed_dir).await?;
                responder.send(result)?;
            }
            other => anyhow::bail!("Unexpected Realm request: {other:?}"),
        }
    }
    Ok(())
}

async fn serve_console(mut stream: fconsole::LauncherRequestStream) -> anyhow::Result<()> {
    while let Some(request) = stream.try_next().await? {
        match request {
            fconsole::LauncherRequest::Launch { payload, responder } => {
                let Some(fconsole::IoHandles::PtySocket(socket)) = payload.io_handles else {
                    anyhow::bail!("Expected PtySocket, got {:?}", payload.io_handles);
                };
                let command = payload.args.as_deref().and_then(|args| match args {
                    [cmd] => Some(cmd.as_str()),
                    _ => None,
                });
                let output = match command.and_then(|c| c.strip_prefix("echo ")) {
                    Some(text) => format!("{text}\n"),
                    None => format!("fake console: unsupported args {:?}\n", payload.args),
                };
                let mut socket = fasync::Socket::from_socket(socket);
                socket.write_all(output.as_bytes()).await.context("write shell output")?;
                // Closing the socket and replying to Launch ends the adb shell stream.
                drop(socket);
                responder.send(Ok(0))?;
            }
            other => anyhow::bail!("Unexpected console Launcher request: {other:?}"),
        }
    }
    Ok(())
}

async fn serve_lifecycle(mut stream: fsys::LifecycleControllerRequestStream) -> anyhow::Result<()> {
    while let Some(request) = stream.try_next().await? {
        match request {
            fsys::LifecycleControllerRequest::ResolveInstance { responder, .. } => {
                responder.send(Ok(()))?;
            }
            other => anyhow::bail!("Unexpected LifecycleController request: {other:?}"),
        }
    }
    Ok(())
}

async fn serve_realm_query(
    mut stream: fsys::RealmQueryRequestStream,
    file_sync_dir: String,
) -> anyhow::Result<()> {
    while let Some(request) = stream.try_next().await? {
        match request {
            fsys::RealmQueryRequest::ConstructNamespace { responder, .. } => {
                let (directory, server_end) = fidl::endpoints::create_endpoints();
                open_file_sync_dir(&file_sync_dir, server_end)?;
                responder.send(Ok(vec![fcrunner::ComponentNamespaceEntry {
                    path: Some("/data".to_string()),
                    directory: Some(directory),
                    ..Default::default()
                }]))?;
            }
            other => anyhow::bail!("Unexpected RealmQuery request: {other:?}"),
        }
    }
    Ok(())
}

fn open_file_sync_dir(
    file_sync_dir: &str,
    server_end: ServerEnd<fio::DirectoryMarker>,
) -> anyhow::Result<()> {
    fuchsia_fs::directory::open_channel_in_namespace(
        file_sync_dir,
        fio::PERM_READABLE | fio::PERM_WRITABLE,
        server_end,
    )
    .context("open file sync directory")
}
