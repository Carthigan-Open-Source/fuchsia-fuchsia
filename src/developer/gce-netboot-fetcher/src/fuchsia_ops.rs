// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::BlockingRunner;
use crate::http::{ArtifactStorage, ArtifactWriter, HttpError};
use crate::paver::{
    AbrConfig, AbrSlotState, AbrSlotStatus, AbrUnbootableReason, PaverError, PaverOps, RebootOps,
};
use fidl_fuchsia_hardware_power_statecontrol::{
    AdminProxy, ShutdownAction, ShutdownOptions, ShutdownReason,
};
use fidl_fuchsia_mem::Buffer;
use fidl_fuchsia_paver::{
    Asset, BootManagerMarker, BootManagerProxy, Configuration, ConfigurationStatus, DataSinkMarker,
    DataSinkProxy, PaverProxy, UnbootableReason,
};

#[derive(Debug, Default, Clone, Copy)]
pub struct FuchsiaUnblockRunner;

impl BlockingRunner for FuchsiaUnblockRunner {
    async fn run_blocking<F, R>(&self, f: F) -> R
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        fuchsia_async::unblock(f).await
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct VmoStorage;

pub struct VmoWriter {
    vmo: zx::Vmo,
    expected_size: u64,
    offset: u64,
}

impl ArtifactStorage for VmoStorage {
    type Buffer = Buffer;
    type Writer = VmoWriter;

    fn allocate(&self, expected_size: u64) -> Result<Self::Writer, HttpError> {
        let vmo = zx::Vmo::create(expected_size).map_err(|status| {
            HttpError::Storage(format!("failed to create VMO ({expected_size}B): {status}"))
        })?;
        Ok(VmoWriter { vmo, expected_size, offset: 0 })
    }
}

impl ArtifactWriter for VmoWriter {
    type Output = Buffer;

    fn write_chunk(&mut self, bytes: &[u8]) -> Result<(), HttpError> {
        let next_offset = self
            .offset
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| HttpError::Storage("VMO write offset overflow".to_owned()))?;
        if next_offset > self.expected_size {
            return Err(HttpError::Storage(format!(
                "VMO write ({next_offset}) exceeds allocated size ({})",
                self.expected_size
            )));
        }
        self.vmo
            .write(bytes, self.offset)
            .map_err(|status| HttpError::Storage(format!("VMO write failed: {status}")))?;
        self.offset = next_offset;
        Ok(())
    }

    fn finish(self) -> Result<Self::Output, HttpError> {
        if self.offset != self.expected_size {
            return Err(HttpError::Storage(format!(
                "VMO incomplete: wrote {} of {} bytes",
                self.offset, self.expected_size
            )));
        }
        Ok(Buffer { vmo: self.vmo, size: self.expected_size })
    }
}

pub struct FidlPaverOps {
    data_sink: DataSinkProxy,
    boot_manager: BootManagerProxy,
}

impl FidlPaverOps {
    pub fn from_paver_proxy(paver: &PaverProxy) -> Result<Self, PaverError> {
        let (data_sink, data_sink_server) = fidl::endpoints::create_proxy::<DataSinkMarker>();
        paver
            .find_data_sink(data_sink_server)
            .map_err(|e| PaverError::Backend { op: "Paver.FindDataSink", detail: e.to_string() })?;

        let (boot_manager, boot_manager_server) =
            fidl::endpoints::create_proxy::<BootManagerMarker>();
        paver.find_boot_manager(boot_manager_server).map_err(|e| PaverError::Backend {
            op: "Paver.FindBootManager",
            detail: e.to_string(),
        })?;

        Ok(Self { data_sink, boot_manager })
    }
}

fn map_config(cfg: Configuration) -> AbrConfig {
    match cfg {
        Configuration::A => AbrConfig::A,
        Configuration::B => AbrConfig::B,
        Configuration::Recovery => AbrConfig::Recovery,
    }
}

fn map_status(status: ConfigurationStatus) -> AbrSlotStatus {
    match status {
        ConfigurationStatus::Healthy => AbrSlotStatus::Healthy,
        ConfigurationStatus::Pending => AbrSlotStatus::Pending,
        ConfigurationStatus::Unbootable => AbrSlotStatus::Unbootable,
    }
}

fn map_unbootable_reason(reason: UnbootableReason) -> AbrUnbootableReason {
    match reason {
        UnbootableReason::None => AbrUnbootableReason::None,
        UnbootableReason::NoMoreTries => AbrUnbootableReason::NoMoreTries,
        UnbootableReason::OsRequested => AbrUnbootableReason::OsRequested,
        UnbootableReason::VerificationFailure => AbrUnbootableReason::VerificationFailure,
        _ => AbrUnbootableReason::Unknown,
    }
}

fn check_zx_status(op: &'static str, raw: i32) -> Result<(), PaverError> {
    zx::Status::ok(raw).map_err(|status| PaverError::Backend { op, detail: status.to_string() })
}

impl PaverOps<Buffer> for FidlPaverOps {
    async fn query_current_configuration(&self) -> Result<AbrConfig, PaverError> {
        let res = self.boot_manager.query_current_configuration().await.map_err(|e| {
            PaverError::Backend {
                op: "BootManager.QueryCurrentConfiguration",
                detail: e.to_string(),
            }
        })?;
        res.map(map_config).map_err(|raw| PaverError::Backend {
            op: "BootManager.QueryCurrentConfiguration",
            detail: zx::Status::err_from_raw(raw).to_string(),
        })
    }

    async fn query_last_set_active(&self) -> Result<Option<AbrConfig>, PaverError> {
        let res = self.boot_manager.query_configuration_last_set_active().await.map_err(|e| {
            PaverError::Backend {
                op: "BootManager.QueryConfigurationLastSetActive",
                detail: e.to_string(),
            }
        })?;
        match res {
            Ok(cfg) => Ok(Some(map_config(cfg))),
            Err(raw) => {
                let status = zx::Status::err_from_raw(raw);
                if status == zx::Status::NOT_SUPPORTED {
                    Ok(None)
                } else {
                    Err(PaverError::Backend {
                        op: "BootManager.QueryConfigurationLastSetActive",
                        detail: status.to_string(),
                    })
                }
            }
        }
    }

    async fn query_slot_a_state(&self) -> Result<AbrSlotState, PaverError> {
        let res = self
            .boot_manager
            .query_configuration_status_and_boot_attempts(Configuration::A)
            .await
            .map_err(|e| PaverError::Backend {
                op: "BootManager.QueryConfigurationStatusAndBootAttempts",
                detail: e.to_string(),
            })?;

        match res {
            Ok(info) => {
                let status = info.status.ok_or_else(|| PaverError::Backend {
                    op: "BootManager.QueryConfigurationStatusAndBootAttempts",
                    detail: "missing status field".to_owned(),
                })?;
                Ok(AbrSlotState {
                    status: map_status(status),
                    unbootable_reason: info.unbootable_reason.map(map_unbootable_reason),
                    boot_attempts: u32::from(info.boot_attempts.unwrap_or(0)),
                })
            }
            Err(raw) => Err(PaverError::Backend {
                op: "BootManager.QueryConfigurationStatusAndBootAttempts",
                detail: zx::Status::err_from_raw(raw).to_string(),
            }),
        }
    }

    async fn write_zbi_a(&self, buffer: Buffer) -> Result<(), PaverError> {
        let raw =
            self.data_sink.write_asset(Configuration::A, Asset::Kernel, buffer).await.map_err(
                |e| PaverError::Backend {
                    op: "DataSink.WriteAsset(Kernel)",
                    detail: e.to_string(),
                },
            )?;
        check_zx_status("DataSink.WriteAsset(Kernel)", raw)
    }

    async fn write_vbmeta_a(&self, buffer: Buffer) -> Result<(), PaverError> {
        let raw = self
            .data_sink
            .write_asset(Configuration::A, Asset::VerifiedBootMetadata, buffer)
            .await
            .map_err(|e| PaverError::Backend {
                op: "DataSink.WriteAsset(VerifiedBootMetadata)",
                detail: e.to_string(),
            })?;
        check_zx_status("DataSink.WriteAsset(VerifiedBootMetadata)", raw)
    }

    async fn write_sparse_fvm(&self, buffer: Buffer) -> Result<(), PaverError> {
        let res = self.data_sink.write_sparse_volume(buffer).await.map_err(|e| {
            PaverError::Backend { op: "DataSink.WriteSparseVolume", detail: e.to_string() }
        })?;
        res.map_err(|raw| PaverError::Backend {
            op: "DataSink.WriteSparseVolume",
            detail: zx::Status::err_from_raw(raw).to_string(),
        })
    }

    async fn flush_data_sink(&self) -> Result<(), PaverError> {
        let raw = self
            .data_sink
            .flush()
            .await
            .map_err(|e| PaverError::Backend { op: "DataSink.Flush", detail: e.to_string() })?;
        check_zx_status("DataSink.Flush", raw)
    }

    async fn set_slot_a_active(&self) -> Result<(), PaverError> {
        let raw =
            self.boot_manager.set_configuration_active(Configuration::A).await.map_err(|e| {
                PaverError::Backend {
                    op: "BootManager.SetConfigurationActive",
                    detail: e.to_string(),
                }
            })?;
        check_zx_status("BootManager.SetConfigurationActive", raw)
    }

    async fn flush_boot_manager(&self) -> Result<(), PaverError> {
        let raw = self
            .boot_manager
            .flush()
            .await
            .map_err(|e| PaverError::Backend { op: "BootManager.Flush", detail: e.to_string() })?;
        check_zx_status("BootManager.Flush", raw)
    }
}

pub struct FidlPowerOps {
    admin: AdminProxy,
}

impl FidlPowerOps {
    pub fn new(admin: AdminProxy) -> Self {
        Self { admin }
    }
}

impl RebootOps for FidlPowerOps {
    async fn reboot_zbi_swap(&self) -> Result<(), PaverError> {
        let res = self
            .admin
            .shutdown(&ShutdownOptions {
                action: Some(ShutdownAction::Reboot),
                reasons: Some(vec![ShutdownReason::ZbiSwap]),
                ..Default::default()
            })
            .await
            .map_err(|e| PaverError::Backend { op: "Admin.Shutdown", detail: e.to_string() })?;
        res.map_err(|raw| PaverError::Backend {
            op: "Admin.Shutdown",
            detail: zx::Status::err_from_raw(raw).to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::RetryPolicy;
    use crate::http::test_support::{CountingRejectConnector, HttpRouteMap, spawn_routed_http};
    use crate::metadata::{ANDROID_SPARSE_MAGIC, encode_lower_hex};
    use crate::{FetcherConfig, FetcherError, MemoryLogSink, run_netboot};
    use fidl_fuchsia_hardware_power_statecontrol::{AdminMarker, AdminRequest};
    use fidl_fuchsia_paver::{
        BootManagerQueryConfigurationStatusAndBootAttemptsResponse, BootManagerRequest,
        DataSinkRequest, PaverMarker, PaverRequest,
    };
    use fuchsia_async as fasync;
    use futures::StreamExt;
    use futures::lock::Mutex;
    use sha2::{Digest, Sha256};
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    #[derive(Debug, Default)]
    struct MockServerState {
        current_config: Option<Configuration>,
        last_set_active: Option<Configuration>,
        slot_a_status: Option<ConfigurationStatus>,
        slot_a_unbootable_reason: Option<UnbootableReason>,
        slot_a_attempts: u8,
        slot_a_attempts_not_supported: bool,
        events: Vec<String>,
        written_zbi: Option<Vec<u8>>,
        written_vbmeta: Option<Vec<u8>>,
        written_sparse: Option<Vec<u8>>,
        reboot_options: Option<(Option<ShutdownAction>, Option<Vec<ShutdownReason>>)>,
    }

    impl MockServerState {
        fn fresh_recovery_00() -> Self {
            Self {
                current_config: Some(Configuration::Recovery),
                // Matches real libabr on make-fuchsia-vol --abr-boot r ([0,0] unbootable slots).
                last_set_active: Some(Configuration::A),
                slot_a_status: Some(ConfigurationStatus::Unbootable),
                slot_a_unbootable_reason: Some(UnbootableReason::None),
                slot_a_attempts: 0,
                ..Default::default()
            }
        }
    }

    fn read_vmo_bytes(buf: &Buffer) -> Vec<u8> {
        let info = buf.vmo.info().expect("vmo info");
        assert!(
            !info.flags.contains(zx::VmoInfoFlags::RESIZABLE),
            "expected non-resizable VMO for paver attachment"
        );
        let len = usize::try_from(buf.size).expect("vmo size fits usize");
        let mut out = vec![0u8; len];
        buf.vmo.read(&mut out, 0).expect("vmo read");
        out
    }

    async fn serve_paver(
        mut stream: fidl_fuchsia_paver::PaverRequestStream,
        state: Arc<Mutex<MockServerState>>,
        scope: fasync::ScopeHandle,
    ) {
        while let Some(Ok(req)) = stream.next().await {
            match req {
                PaverRequest::FindDataSink { data_sink, .. } => {
                    let st = state.clone();
                    let mut ds_stream = data_sink.into_stream();
                    scope.spawn(async move {
                        while let Some(Ok(ds_req)) = ds_stream.next().await {
                            match ds_req {
                                DataSinkRequest::WriteAsset {
                                    configuration,
                                    asset,
                                    payload,
                                    responder,
                                } => {
                                    let data = read_vmo_bytes(&payload);
                                    let mut guard = st.lock().await;
                                    match (configuration, asset) {
                                        (Configuration::A, Asset::Kernel) => {
                                            guard.events.push("write_zbi_a".to_owned());
                                            guard.written_zbi = Some(data);
                                        }
                                        (Configuration::A, Asset::VerifiedBootMetadata) => {
                                            guard.events.push("write_vbmeta_a".to_owned());
                                            guard.written_vbmeta = Some(data);
                                        }
                                        _ => {
                                            let _ =
                                                responder.send(zx::Status::INVALID_ARGS.into_raw());
                                            continue;
                                        }
                                    }
                                    let _ = responder.send(zx::Status::result_into_raw(Ok(())));
                                }
                                DataSinkRequest::WriteSparseVolume { payload, responder } => {
                                    let data = read_vmo_bytes(&payload);
                                    let mut guard = st.lock().await;
                                    guard.events.push("write_sparse_volume".to_owned());
                                    guard.written_sparse = Some(data);
                                    let _ = responder.send(Ok(()));
                                }
                                DataSinkRequest::Flush { responder } => {
                                    st.lock().await.events.push("flush_data_sink".to_owned());
                                    let _ = responder.send(zx::Status::result_into_raw(Ok(())));
                                }
                                _ => {}
                            }
                        }
                    });
                }
                PaverRequest::FindBootManager { boot_manager, .. } => {
                    let st = state.clone();
                    let mut bm_stream = boot_manager.into_stream();
                    scope.spawn(async move {
                        while let Some(Ok(bm_req)) = bm_stream.next().await {
                            match bm_req {
                                BootManagerRequest::QueryCurrentConfiguration { responder } => {
                                    let guard = st.lock().await;
                                    match guard.current_config {
                                        Some(c) => {
                                            let _ = responder.send(Ok(c));
                                        }
                                        None => {
                                            let _ = responder
                                                .send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                                        }
                                    }
                                }
                                BootManagerRequest::QueryConfigurationLastSetActive {
                                    responder,
                                } => {
                                    let guard = st.lock().await;
                                    match guard.last_set_active {
                                        Some(c) => {
                                            let _ = responder.send(Ok(c));
                                        }
                                        None => {
                                            let _ = responder
                                                .send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                                        }
                                    }
                                }
                                BootManagerRequest::QueryConfigurationStatus {
                                    configuration,
                                    responder,
                                } => {
                                    if configuration != Configuration::A {
                                        let _ = responder
                                            .send(Err(zx::Status::INVALID_ARGS.into_raw()));
                                        continue;
                                    }
                                    st.lock().await.events.push("query_status_fallback".to_owned());
                                    let _ = responder.send(Ok(ConfigurationStatus::Unbootable));
                                }
                                BootManagerRequest::QueryConfigurationStatusAndBootAttempts {
                                    configuration,
                                    responder,
                                } => {
                                    if configuration != Configuration::A {
                                        let _ = responder
                                            .send(Err(zx::Status::INVALID_ARGS.into_raw()));
                                        continue;
                                    }
                                    let guard = st.lock().await;
                                    if guard.slot_a_attempts_not_supported {
                                        let _ = responder
                                            .send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                                        continue;
                                    }
                                    let _ = responder.send(Ok(
                                        &BootManagerQueryConfigurationStatusAndBootAttemptsResponse {
                                            status: Some(
                                                guard
                                                    .slot_a_status
                                                    .unwrap_or(ConfigurationStatus::Unbootable),
                                            ),
                                            boot_attempts: Some(guard.slot_a_attempts),
                                            unbootable_reason: guard.slot_a_unbootable_reason,
                                            ..Default::default()
                                        },
                                    ));
                                }
                                BootManagerRequest::SetConfigurationActive {
                                    configuration,
                                    responder,
                                } => {
                                    let mut guard = st.lock().await;
                                    if configuration == Configuration::A {
                                        guard.events.push("set_slot_a_active".to_owned());
                                        guard.last_set_active = Some(Configuration::A);
                                        guard.slot_a_status = Some(ConfigurationStatus::Pending);
                                        let _ = responder.send(zx::Status::result_into_raw(Ok(())));
                                    } else {
                                        let _ = responder.send(zx::Status::INVALID_ARGS.into_raw());
                                    }
                                }
                                BootManagerRequest::Flush { responder } => {
                                    st.lock().await.events.push("flush_boot_manager".to_owned());
                                    let _ = responder.send(zx::Status::result_into_raw(Ok(())));
                                }
                                _ => {}
                            }
                        }
                    });
                }
                _ => {}
            }
        }
    }

    async fn serve_admin(
        mut stream: fidl_fuchsia_hardware_power_statecontrol::AdminRequestStream,
        state: Arc<Mutex<MockServerState>>,
    ) {
        while let Some(Ok(req)) = stream.next().await {
            match req {
                AdminRequest::Shutdown { options, responder } => {
                    let mut guard = state.lock().await;
                    guard.events.push("admin_shutdown".to_owned());
                    guard.reboot_options = Some((options.action, options.reasons));
                    let _ = responder.send(Ok(()));
                }
                _ => {}
            }
        }
    }

    fn sha256_hex(data: &[u8]) -> String {
        let digest: [u8; 32] = Sha256::digest(data).into();
        encode_lower_hex(&digest)
    }

    fn fast_retry() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 2,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(2),
            connect_timeout: Duration::from_secs(2),
            io_timeout: Duration::from_secs(2),
        }
    }

    #[fuchsia::test]
    async fn fidl_core_mode_streams_vmo_paves_flushes_and_reboots() {
        let zbi_payload = b"BOOT_ZBI_BYTES_STAGE2".to_vec();
        let vbmeta_payload = b"VBMETA_STAGE2".to_vec();
        let mut sparse_payload = ANDROID_SPARSE_MAGIC.to_vec();
        sparse_payload.extend_from_slice(&[0x11; 64]);

        let manifest_json = format!(
            r#"{{
                "version": 1,
                "mode": "core",
                "zbi": {{"url": "http://10.0.0.5:8083/secret-tok/zbi", "sha256": "{}", "size": {}}},
                "vbmeta": {{"url": "http://10.0.0.5:8083/secret-tok/vbmeta", "sha256": "{}", "size": {}}},
                "storage": {{"partition": "fvm", "format": "android_sparse", "url": "http://10.0.0.5:8083/secret-tok/fvm.sparse", "sha256": "{}", "size": {}}},
                "boot_nonce": "0123456789abcdef"
            }}"#,
            sha256_hex(&zbi_payload),
            zbi_payload.len(),
            sha256_hex(&vbmeta_payload),
            vbmeta_payload.len(),
            sha256_hex(&sparse_payload),
            sparse_payload.len(),
        );

        let mut routes = HttpRouteMap::new();
        routes.insert(
            "/computeMetadata/v1/instance/attributes/fuchsia-boot".to_owned(),
            (200, vec![("Metadata-Flavor", "Google")], manifest_json.into_bytes()),
        );
        routes.insert("/secret-tok/zbi".to_owned(), (200, vec![], zbi_payload.clone()));
        routes.insert("/secret-tok/vbmeta".to_owned(), (200, vec![], vbmeta_payload.clone()));
        routes.insert("/secret-tok/fvm.sparse".to_owned(), (200, vec![], sparse_payload.clone()));

        let fake_metadata: SocketAddr = "169.254.169.254:80".parse().unwrap();
        let fake_artifact: SocketAddr = "10.0.0.5:8083".parse().unwrap();
        let (connector, http_handle) = spawn_routed_http([fake_metadata, fake_artifact], routes);

        let state = Arc::new(Mutex::new(MockServerState::fresh_recovery_00()));
        let scope = fasync::Scope::new();
        let (paver_proxy, paver_stream) = fidl::endpoints::create_proxy_and_stream::<PaverMarker>();
        let (admin_proxy, admin_stream) = fidl::endpoints::create_proxy_and_stream::<AdminMarker>();

        let scope_handle = scope.as_handle().clone();
        let st_paver = state.clone();
        scope.spawn(serve_paver(paver_stream, st_paver, scope_handle));
        scope.spawn(serve_admin(admin_stream, state.clone()));

        let paver_ops = FidlPaverOps::from_paver_proxy(&paver_proxy).expect("from_paver");
        let power_ops = FidlPowerOps::new(admin_proxy);
        let log = MemoryLogSink::default();
        let config = FetcherConfig { metadata_addr: fake_metadata, retry: fast_retry() };

        let outcome = run_netboot(
            &config,
            &connector,
            &VmoStorage,
            &FuchsiaUnblockRunner,
            &paver_ops,
            &power_ops,
            &log,
        )
        .await
        .expect("core netboot should succeed");

        assert_eq!(outcome.boot_nonce, "0123456789abcdef");

        let guard = state.lock().await;
        assert_eq!(guard.written_zbi.as_deref(), Some(zbi_payload.as_slice()));
        assert_eq!(guard.written_vbmeta.as_deref(), Some(vbmeta_payload.as_slice()));
        assert_eq!(guard.written_sparse.as_deref(), Some(sparse_payload.as_slice()));
        assert_eq!(
            guard.events,
            vec![
                "write_zbi_a",
                "write_vbmeta_a",
                "write_sparse_volume",
                "flush_data_sink",
                "set_slot_a_active",
                "flush_boot_manager",
                "admin_shutdown",
            ]
        );
        assert_eq!(
            guard.reboot_options,
            Some((Some(ShutdownAction::Reboot), Some(vec![ShutdownReason::ZbiSwap])))
        );

        let logs = log.joined();
        assert!(logs.contains("[gce-netboot] HANDOFF 0123456789abcdef"));
        assert!(!logs.contains("secret-tok"));
        assert!(!logs.contains("$ "));

        drop(guard);
        scope.cancel().await;
        http_handle.join();
    }

    #[fuchsia::test]
    async fn fidl_sha256_mismatch_fails_closed_without_activating_or_rebooting() {
        let zbi_payload = b"ACTUAL_BYTES_CORRUPTED".to_vec();
        let bad_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let manifest_json = format!(
            r#"{{
                "version": 1,
                "mode": "bringup",
                "zbi": {{"url": "http://10.0.0.5:8083/secret-tok/zbi", "sha256": "{bad_hash}", "size": {}}},
                "boot_nonce": "fedcba9876543210"
            }}"#,
            zbi_payload.len(),
        );

        let mut routes = HttpRouteMap::new();
        routes.insert(
            "/computeMetadata/v1/instance/attributes/fuchsia-boot".to_owned(),
            (200, vec![("Metadata-Flavor", "Google")], manifest_json.into_bytes()),
        );
        routes.insert("/secret-tok/zbi".to_owned(), (200, vec![], zbi_payload));

        let fake_metadata: SocketAddr = "169.254.169.254:80".parse().unwrap();
        let fake_artifact: SocketAddr = "10.0.0.5:8083".parse().unwrap();
        let (connector, http_handle) = spawn_routed_http([fake_metadata, fake_artifact], routes);

        let state = Arc::new(Mutex::new(MockServerState::fresh_recovery_00()));
        let scope = fasync::Scope::new();
        let (paver_proxy, paver_stream) = fidl::endpoints::create_proxy_and_stream::<PaverMarker>();
        let (admin_proxy, admin_stream) = fidl::endpoints::create_proxy_and_stream::<AdminMarker>();

        let scope_handle = scope.as_handle().clone();
        scope.spawn(serve_paver(paver_stream, state.clone(), scope_handle));
        scope.spawn(serve_admin(admin_stream, state.clone()));

        let paver_ops = FidlPaverOps::from_paver_proxy(&paver_proxy).expect("from_paver");
        let power_ops = FidlPowerOps::new(admin_proxy);
        let log = MemoryLogSink::default();
        let config = FetcherConfig { metadata_addr: fake_metadata, retry: fast_retry() };

        let err = run_netboot(
            &config,
            &connector,
            &VmoStorage,
            &FuchsiaUnblockRunner,
            &paver_ops,
            &power_ops,
            &log,
        )
        .await
        .expect_err("sha mismatch must fail");

        assert!(matches!(err, FetcherError::Http(HttpError::Sha256Mismatch { .. })));
        let guard = state.lock().await;
        assert!(guard.events.is_empty());
        assert!(guard.written_zbi.is_none());
        assert!(guard.reboot_options.is_none());
        assert!(!log.joined().contains("secret-tok"));

        drop(guard);
        scope.cancel().await;
        http_handle.join();
    }

    #[fuchsia::test]
    async fn fidl_abr_loop_guard_blocks_stage2_fallback_before_fetching_metadata() {
        let mut fallback_state = MockServerState::fresh_recovery_00();
        fallback_state.slot_a_unbootable_reason = Some(UnbootableReason::NoMoreTries);
        let state = Arc::new(Mutex::new(fallback_state));

        let scope = fasync::Scope::new();
        let (paver_proxy, paver_stream) = fidl::endpoints::create_proxy_and_stream::<PaverMarker>();
        let (admin_proxy, admin_stream) = fidl::endpoints::create_proxy_and_stream::<AdminMarker>();

        let scope_handle = scope.as_handle().clone();
        scope.spawn(serve_paver(paver_stream, state.clone(), scope_handle));
        scope.spawn(serve_admin(admin_stream, state.clone()));

        let paver_ops = FidlPaverOps::from_paver_proxy(&paver_proxy).expect("from_paver");
        let power_ops = FidlPowerOps::new(admin_proxy);
        let log = MemoryLogSink::default();
        let config = FetcherConfig {
            metadata_addr: "169.254.169.254:80".parse().unwrap(),
            retry: fast_retry(),
        };
        let connector = CountingRejectConnector::default();

        let err = run_netboot(
            &config,
            &connector,
            &VmoStorage,
            &FuchsiaUnblockRunner,
            &paver_ops,
            &power_ops,
            &log,
        )
        .await
        .expect_err("Stage-2 fallback must fail closed");

        assert!(matches!(err, FetcherError::Paver(PaverError::LoopGuardTriggered(_))));
        assert_eq!(connector.calls(), 0);
        let guard = state.lock().await;
        assert!(guard.events.is_empty());

        drop(guard);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn fidl_abr_missing_unbootable_reason_and_not_supported_fail_closed() {
        // 1. Omitted unbootable_reason in QueryConfigurationStatusAndBootAttempts response fails closed.
        let mut missing_reason = MockServerState::fresh_recovery_00();
        missing_reason.slot_a_unbootable_reason = None;
        let state = Arc::new(Mutex::new(missing_reason));

        let scope = fasync::Scope::new();
        let (paver_proxy, paver_stream) = fidl::endpoints::create_proxy_and_stream::<PaverMarker>();
        let (admin_proxy, admin_stream) = fidl::endpoints::create_proxy_and_stream::<AdminMarker>();
        scope.spawn(serve_paver(paver_stream, state.clone(), scope.as_handle().clone()));
        scope.spawn(serve_admin(admin_stream, state.clone()));

        let paver_ops = FidlPaverOps::from_paver_proxy(&paver_proxy).expect("from_paver");
        let power_ops = FidlPowerOps::new(admin_proxy);
        let log = MemoryLogSink::default();
        let config = FetcherConfig {
            metadata_addr: "169.254.169.254:80".parse().unwrap(),
            retry: fast_retry(),
        };
        let connector = CountingRejectConnector::default();

        let err = run_netboot(
            &config,
            &connector,
            &VmoStorage,
            &FuchsiaUnblockRunner,
            &paver_ops,
            &power_ops,
            &log,
        )
        .await
        .expect_err("omitted unbootable_reason must fail closed");
        assert!(matches!(err, FetcherError::Paver(PaverError::LoopGuardTriggered(_))));
        assert_eq!(connector.calls(), 0);
        assert!(state.lock().await.events.is_empty());
        scope.cancel().await;

        // 2. QueryConfigurationStatusAndBootAttempts NOT_SUPPORTED propagates without falling back.
        let mut not_supported = MockServerState::fresh_recovery_00();
        not_supported.slot_a_attempts_not_supported = true;
        let state2 = Arc::new(Mutex::new(not_supported));

        let scope2 = fasync::Scope::new();
        let (paver_proxy2, paver_stream2) =
            fidl::endpoints::create_proxy_and_stream::<PaverMarker>();
        let (admin_proxy2, admin_stream2) =
            fidl::endpoints::create_proxy_and_stream::<AdminMarker>();
        scope2.spawn(serve_paver(paver_stream2, state2.clone(), scope2.as_handle().clone()));
        scope2.spawn(serve_admin(admin_stream2, state2.clone()));

        let paver_ops2 = FidlPaverOps::from_paver_proxy(&paver_proxy2).expect("from_paver");
        let power_ops2 = FidlPowerOps::new(admin_proxy2);
        let log2 = MemoryLogSink::default();
        let connector2 = CountingRejectConnector::default();

        let err2 = run_netboot(
            &config,
            &connector2,
            &VmoStorage,
            &FuchsiaUnblockRunner,
            &paver_ops2,
            &power_ops2,
            &log2,
        )
        .await
        .expect_err("NOT_SUPPORTED must propagate");
        assert!(matches!(
            err2,
            FetcherError::Paver(PaverError::Backend {
                op: "BootManager.QueryConfigurationStatusAndBootAttempts",
                ..
            })
        ));
        assert_eq!(connector2.calls(), 0);
        assert!(state2.lock().await.events.is_empty());
        scope2.cancel().await;
    }
}
