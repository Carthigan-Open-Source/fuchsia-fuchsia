// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Serves the snapshot of the previous boot over `PreviousBootDataProvider`.

use crate::cache::{ACTIVE_FILE_NAME, METADATA_FILE_NAME, Metadata};
use anyhow::Error;
use fidl::endpoints::{Proxy, Responder};
use fidl_fuchsia_diagnostics_persistence as fpersistence;
use fidl_fuchsia_io as fio;
use futures::TryStreamExt;
use log::{info, warn};
use std::path::Path;
use zx::{BootInstant, MonotonicInstant};

/// Serves the requests on `stream` from the snapshot in `<cache_dir>/previous_boot`.
///
/// A request must ask for zlib-compressed JSON; otherwise the connection is closed with
/// `NOT_SUPPORTED`. The reply is sent once `ready` resolves, and is empty if no snapshot is
/// stored. If `ready` is dropped, the connection is closed without a reply.
pub(crate) async fn handle_previous_boot_data_provider(
    mut stream: fpersistence::PreviousBootDataProviderRequestStream,
    cache_dir: &Path,
    ready: futures::future::Shared<futures::channel::oneshot::Receiver<()>>,
) -> Result<(), Error> {
    while let Some(request) = stream.try_next().await? {
        match request {
            fpersistence::PreviousBootDataProviderRequest::WatchPreviousBootData {
                options,
                responder,
            } => {
                // Both options are required: the stored snapshot is always zlib-compressed JSON,
                // and a client that leaves an option unset has not said it can consume it.
                if (options.format, options.compression)
                    != (
                        Some(fpersistence::InspectFormat::Json),
                        Some(fpersistence::Compression::ZlibRfc1950),
                    )
                {
                    warn!(options:?; "WatchPreviousBootData requires format JSON and compression ZLIB_RFC_1950; closing with NOT_SUPPORTED");
                    responder.control_handle().shutdown_with_epitaph(zx::Status::NOT_SUPPORTED);
                    return Ok(());
                }

                info!("Received WatchPreviousBootData request, awaiting ready signal...");
                if ready.clone().await.is_err() {
                    warn!("Update check failed or cancelled; will not serve previous boot data");
                    return Ok(());
                }
                info!("Ready signal received in WatchPreviousBootData handler");
                let previous_boot_dir = cache_dir.join("previous_boot");
                let active_file = previous_boot_dir.join(ACTIVE_FILE_NAME);
                let meta_file = previous_boot_dir.join(METADATA_FILE_NAME);

                if !active_file.exists() || !meta_file.exists() {
                    responder.send(fpersistence::PreviousBootData::default())?;
                    continue;
                }

                let meta_bytes = std::fs::read(&meta_file)?;
                let metadata: Metadata = serde_json::from_slice(&meta_bytes)?;

                let active_path_str =
                    active_file.to_str().ok_or_else(|| anyhow::anyhow!("Invalid path"))?;
                let file_proxy =
                    fuchsia_fs::file::open_in_namespace(active_path_str, fio::PERM_READABLE)?;
                let client_end = file_proxy
                    .into_client_end()
                    .map_err(|_| anyhow::anyhow!("Failed to convert to client end"))?;

                let data = fpersistence::PreviousBootData {
                    monotonic_timestamp: Some(MonotonicInstant::from_nanos(
                        metadata.monotonic_timestamp,
                    )),
                    boot_timestamp: Some(BootInstant::from_nanos(metadata.boot_timestamp)),
                    utc_timestamp_ns: metadata.utc_timestamp_ns,
                    inspect: Some(client_end),
                    format: Some(fpersistence::InspectFormat::Json),
                    compression: Some(fpersistence::Compression::ZlibRfc1950),
                    ..Default::default()
                };

                responder.send(data)?;
            }
            fpersistence::PreviousBootDataProviderRequest::_UnknownMethod { .. } => {}
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use fuchsia_async as fasync;
    use futures::FutureExt;
    use tempfile::TempDir;

    fn write_previous_boot_files(cache_dir: &Path, meta: &Metadata) {
        let previous_boot_dir = cache_dir.join("previous_boot");
        std::fs::create_dir_all(&previous_boot_dir).unwrap();
        std::fs::write(
            previous_boot_dir.join(METADATA_FILE_NAME),
            serde_json::to_vec(meta).unwrap(),
        )
        .unwrap();
        std::fs::write(previous_boot_dir.join(ACTIVE_FILE_NAME), b"valid_inspect_zlib").unwrap();
    }

    pub(crate) fn serve_previous_boot_data(
        cache_dir: &Path,
    ) -> (fpersistence::PreviousBootDataProviderProxy, fasync::Scope) {
        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<
            fpersistence::PreviousBootDataProviderMarker,
        >();
        let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
        let _ = ready_tx.send(());
        let ready = ready_rx.shared();
        let scope = fasync::Scope::new();
        let cache_dir = cache_dir.to_path_buf();
        scope.spawn(async move {
            let _ = handle_previous_boot_data_provider(stream, &cache_dir, ready).await;
        });
        (proxy, scope)
    }

    pub(crate) fn supported_options() -> fpersistence::PreviousBootDataProviderOptions {
        fpersistence::PreviousBootDataProviderOptions {
            format: Some(fpersistence::InspectFormat::Json),
            compression: Some(fpersistence::Compression::ZlibRfc1950),
            ..Default::default()
        }
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_handle_previous_boot_data_provider_missing_files() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<
            fpersistence::PreviousBootDataProviderMarker,
        >();

        let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
        let _ = ready_tx.send(());
        let ready = ready_rx.shared();

        let scope = fasync::Scope::new();
        let cache_dir = temp_dir.path().to_path_buf();
        scope.spawn(async move {
            let _ = handle_previous_boot_data_provider(stream, &cache_dir, ready).await;
        });

        let data = proxy.watch_previous_boot_data(&supported_options()).await.unwrap();
        assert!(data.inspect.is_none());
        assert!(data.monotonic_timestamp.is_none());
        assert!(data.boot_timestamp.is_none());
        assert!(data.utc_timestamp_ns.is_none());
        assert_eq!(data, fpersistence::PreviousBootData::default());
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_handle_previous_boot_data_provider_valid_data() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let previous_boot_dir = temp_dir.path().join("previous_boot");
        std::fs::create_dir_all(&previous_boot_dir).unwrap();

        let meta = Metadata {
            monotonic_timestamp: 12345,
            boot_timestamp: 67890,
            utc_timestamp_ns: Some(100000),
        };
        let meta_bytes = serde_json::to_vec(&meta).unwrap();
        std::fs::write(previous_boot_dir.join(METADATA_FILE_NAME), meta_bytes).unwrap();
        std::fs::write(previous_boot_dir.join(ACTIVE_FILE_NAME), b"valid_inspect_json").unwrap();

        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<
            fpersistence::PreviousBootDataProviderMarker,
        >();

        let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
        let _ = ready_tx.send(());
        let ready = ready_rx.shared();

        let scope = fasync::Scope::new();
        let cache_dir = temp_dir.path().to_path_buf();
        scope.spawn(async move {
            let _ = handle_previous_boot_data_provider(stream, &cache_dir, ready).await;
        });

        let data = proxy.watch_previous_boot_data(&supported_options()).await.unwrap();
        assert_eq!(data.monotonic_timestamp, Some(MonotonicInstant::from_nanos(12345)));
        assert_eq!(data.boot_timestamp, Some(BootInstant::from_nanos(67890)));
        assert_eq!(data.utc_timestamp_ns, Some(100000));
        assert!(data.inspect.is_some());
        assert_eq!(data.format, Some(fpersistence::InspectFormat::Json));
        assert_eq!(data.compression, Some(fpersistence::Compression::ZlibRfc1950));
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_handle_previous_boot_data_provider_utc_not_available() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let previous_boot_dir = temp_dir.path().join("previous_boot");
        std::fs::create_dir_all(&previous_boot_dir).unwrap();

        let meta =
            Metadata { monotonic_timestamp: 12345, boot_timestamp: 67890, utc_timestamp_ns: None };
        let meta_bytes = serde_json::to_vec(&meta).unwrap();
        std::fs::write(previous_boot_dir.join(METADATA_FILE_NAME), meta_bytes).unwrap();
        std::fs::write(previous_boot_dir.join(ACTIVE_FILE_NAME), b"valid_inspect_json").unwrap();

        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<
            fpersistence::PreviousBootDataProviderMarker,
        >();

        let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
        let _ = ready_tx.send(());
        let ready = ready_rx.shared();

        let scope = fasync::Scope::new();
        let cache_dir = temp_dir.path().to_path_buf();
        scope.spawn(async move {
            let _ = handle_previous_boot_data_provider(stream, &cache_dir, ready).await;
        });

        let data = proxy.watch_previous_boot_data(&supported_options()).await.unwrap();
        assert_eq!(data.monotonic_timestamp, Some(MonotonicInstant::from_nanos(12345)));
        assert_eq!(data.boot_timestamp, Some(BootInstant::from_nanos(67890)));
        assert_eq!(data.utc_timestamp_ns, None);
        assert!(data.inspect.is_some());
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_handle_previous_boot_data_provider_canceled_ready() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<
            fpersistence::PreviousBootDataProviderMarker,
        >();

        let (ready_tx, ready_rx) = futures::channel::oneshot::channel::<()>();
        drop(ready_tx);
        let ready = ready_rx.shared();

        let scope = fasync::Scope::new();
        let cache_dir = temp_dir.path().to_path_buf();
        scope.spawn(async move {
            let _ = handle_previous_boot_data_provider(stream, &cache_dir, ready).await;
        });

        let res = proxy.watch_previous_boot_data(&supported_options()).await;
        assert!(res.is_err());
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_handle_previous_boot_data_provider_rejects_unsupported_options() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let meta =
            Metadata { monotonic_timestamp: 12345, boot_timestamp: 67890, utc_timestamp_ns: None };
        write_previous_boot_files(temp_dir.path(), &meta);

        let json = Some(fpersistence::InspectFormat::Json);
        let zlib = Some(fpersistence::Compression::ZlibRfc1950);
        let unknown_format =
            Some(fpersistence::InspectFormat::from_primitive_allow_unknown(0xdead));
        let unknown_compression =
            Some(fpersistence::Compression::from_primitive_allow_unknown(0xdead));
        for (format, compression) in [
            (None, None),
            (json, None),
            (None, zlib),
            (unknown_format, zlib),
            (json, unknown_compression),
        ] {
            let options = fpersistence::PreviousBootDataProviderOptions {
                format,
                compression,
                ..Default::default()
            };
            let (proxy, _scope) = serve_previous_boot_data(temp_dir.path());
            let res = proxy.watch_previous_boot_data(&options).await;
            assert!(
                matches!(
                    res,
                    Err(fidl::Error::ClientChannelClosed {
                        epitaph: fidl::Epitaph::Explicit(Err(zx::Status::NOT_SUPPORTED)),
                        ..
                    })
                ),
                "unexpected result for {options:?}: {res:?}"
            );
        }
    }
}
