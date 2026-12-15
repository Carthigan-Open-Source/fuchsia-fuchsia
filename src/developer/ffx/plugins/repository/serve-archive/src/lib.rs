// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(test)]
use serde_json as _;

use anyhow::Context as _;
use camino::Utf8PathBuf;
use ffx_config::EnvironmentContext;
use ffx_repository_serve_archive_args::ServeArchiveCommand;
use ffx_repository_server_start::{CommandStatus, ServerStartTool, validate_strict_target};
use ffx_repository_server_start_args::{
    StartCommand, default_alias_conflict_mode, default_tunnel_addr,
};
use ffx_writer::VerifiedMachineWriter;
use fho::{AvailabilityFlag, Deferred, FfxMain, FfxTool, Result};
use package_tool::{RepoCreateCommand, RepoPublishCommand, cmd_repo_create, cmd_repo_publish};
use std::future::Future;
use std::marker::PhantomData;
use target_connector::RetryConnector;
use target_holders::{HostAddrHolder, RemoteControlProxyHolder, TargetInfoQueryHolder};
use tempfile::TempDir;

pub trait ServeArchiveTools {
    fn serve_archive(
        cmd: ServeArchiveCommand,
        context: EnvironmentContext,
        target_spec: Deferred<TargetInfoQueryHolder>,
        rcs_proxy_connector: RetryConnector<RemoteControlProxyHolder>,
        host_address: Deferred<HostAddrHolder>,
        writer: VerifiedMachineWriter<CommandStatus>,
    ) -> impl Future<Output = Result<()>>;
}

pub struct DefaultServeArchiveTools {}

impl ServeArchiveTools for DefaultServeArchiveTools {
    async fn serve_archive(
        cmd: ServeArchiveCommand,
        context: EnvironmentContext,
        target_spec: Deferred<TargetInfoQueryHolder>,
        rcs_proxy_connector: RetryConnector<RemoteControlProxyHolder>,
        host_address: Deferred<HostAddrHolder>,
        writer: VerifiedMachineWriter<CommandStatus>,
    ) -> Result<()> {
        let ServeArchiveCommand {
            archive,
            repository,
            address,
            alias,
            tunnel_addr,
            no_device,
            delivery_blob_type,
        } = cmd;

        // Fail fast before creating a temporary repository and copying archive blobs.
        if !no_device {
            validate_strict_target(&context)?;
        }

        let temp_dir = TempDir::new().context("failed to create temporary directory for repo")?;
        let temp_dir_path = Utf8PathBuf::from_path_buf(temp_dir.path().to_path_buf())
            .expect("temporary directory path is not valid UTF-8");

        let create_cmd = RepoCreateCommand {
            time_versioning: false,
            keys: None,
            repo_path: temp_dir_path.clone(),
        };

        cmd_repo_create(create_cmd)
            .await
            .map_err(|e| fho::user_error!(format!("Failed to initialize temporary repo: {}", e)))?;

        let publish_cmd = RepoPublishCommand {
            signing_keys: None,
            trusted_keys: None,
            trusted_root: None,
            package_manifests: vec![],
            package_list_manifests: vec![],
            package_archives: vec![archive],
            product_bundle: vec![],
            time_versioning: false,
            metadata_current_time: chrono::Utc::now(),
            refresh_root: false,
            clean: false,
            depfile: None,
            copy_mode: fuchsia_repo::repository::CopyMode::Copy,
            delivery_blob_type,
            delivery_blob_config: None,
            watch: false,
            ignore_missing_packages: false,
            blob_manifest: None,
            blob_repo_dir: None,
            repo_path: temp_dir_path.clone(),
        };

        cmd_repo_publish(publish_cmd).await.map_err(|e| {
            fho::user_error!(format!("Failed to publish archive to temporary repo: {}", e))
        })?;

        let start_cmd = StartCommand {
            address: Some(address),
            background: false,
            foreground: true,
            disconnected: false,
            repository: Some(repository),
            trusted_root: None,
            repo_path: Some(temp_dir_path.clone()),
            product_bundle: None,
            alias,
            storage_type: None,
            alias_conflict_mode: default_alias_conflict_mode(),
            port_path: None,
            tunnel_addr: tunnel_addr.or_else(|| Some(default_tunnel_addr())),
            no_device,
            refresh_metadata: false,
            auto_publish: None,
        };

        let start_tool = ServerStartTool {
            cmd: start_cmd,
            context,
            target_spec,
            rcs_proxy_connector,
            host_address: host_address,
        };

        start_tool.main(writer).await?;

        drop(temp_dir);

        Ok(())
    }
}

// `--no-device` serves without talking to a target, so a target is optional at
// CLI validation time; `DefaultServeArchiveTools::serve_archive` and
// `serve_impl_validate_args` still require `--target` in strict mode when
// `--no-device` is not passed.
#[derive(FfxTool)]
#[target(Optional)]
#[check(AvailabilityFlag("repository.serve-archive"))]
pub struct ServeArchiveTool<T: ServeArchiveTools> {
    #[command]
    pub cmd: ServeArchiveCommand,
    pub context: EnvironmentContext,
    pub target_spec: Deferred<TargetInfoQueryHolder>,
    pub rcs_proxy_connector: RetryConnector<RemoteControlProxyHolder>,
    pub host_address: Deferred<HostAddrHolder>,
    _phantom: PhantomData<T>,
}

fho::embedded_plugin!(ServeArchiveTool<DefaultServeArchiveTools>);

impl<T: ServeArchiveTools> FfxMain for ServeArchiveTool<T> {
    type Writer = VerifiedMachineWriter<CommandStatus>;

    type Error = ::fho::Error;

    async fn main(self, writer: Self::Writer) -> Result<()> {
        T::serve_archive(
            self.cmd,
            self.context,
            self.target_spec,
            self.rcs_proxy_connector,
            self.host_address,
            writer,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffx_writer::TestBuffers;
    use fho::{FhoEnvironment, TryFromEnv};

    #[fuchsia::test]
    async fn test_serve_archive_target_need_optional() {
        assert_eq!(
            <ServeArchiveTool<DefaultServeArchiveTools> as fho::FfxTool>::target_need(),
            fho::TargetNeed::Optional
        );
    }

    #[fuchsia::test]
    async fn test_serve_archive_strict_requires_target_before_publish() {
        let runtime_args = ffx_config::runtime::populate_runtime(&[], None).unwrap();
        let strict_ctx =
            EnvironmentContext::strict(ffx_config::environment::ExecutableKind::Test, runtime_args)
                .unwrap();
        let fho_env =
            FhoEnvironment::new_with_args(&strict_ctx, &["some", "repo", "serve-archive"]);
        let target_spec = Deferred::<TargetInfoQueryHolder>::try_from_env(&fho_env).await.unwrap();
        let rcs_proxy_connector =
            RetryConnector::<RemoteControlProxyHolder>::try_from_env(&fho_env).await.unwrap();
        let host_address = Deferred::<HostAddrHolder>::try_from_env(&fho_env).await.unwrap();
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::<CommandStatus>::new_test(None, &buffers);

        // Use a non-existent archive so any attempt to publish before checking the strict-mode
        // target requirement would fail with a publish error instead.
        let cmd = ServeArchiveCommand {
            archive: Utf8PathBuf::from("/nonexistent/archive.far"),
            repository: "devhost".to_string(),
            address: ([127, 0, 0, 1], 0).into(),
            alias: vec![],
            tunnel_addr: None,
            no_device: false,
            delivery_blob_type: Default::default(),
        };

        let err = DefaultServeArchiveTools::serve_archive(
            cmd,
            strict_ctx,
            target_spec,
            rcs_proxy_connector,
            host_address,
            writer,
        )
        .await
        .expect_err("expected missing target error in strict mode");
        assert!(
            err.to_string().contains("Specify `--target <target>`"),
            "expected missing target error before archive publish, got: {err:?}"
        );
    }
}
