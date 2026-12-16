// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Top-level [`Paver`] implementation for Iris.

use crate::boot_manager::IrisBootManager;
use crate::partition::{BOUNCE_VMO_BYTES, IrisBoardPartitions, IrisPartitionMapper};
use futures::lock::Mutex;
use paver_core::boot_manager::BootManager;
use paver_core::partition::BoardPartitions;
use paver_core::paver::Paver;
use std::rc::Rc;

/// Board-specific entry point to construct the top-level [`Paver`] implementation for Iris.
pub fn new_paver(config: paver_core::PaverConfig) -> Rc<IrisPaver> {
    Rc::new(IrisPaver { config, boot_manager_lock: Rc::default() })
}

/// Top-level [`Paver`] implementation for Iris.
#[derive(Debug)]
pub struct IrisPaver {
    config: paver_core::PaverConfig,
    // Serializes `devinfo` + UFS `bBootLunEn` read-modify-write updates across concurrent
    // `FindBootManager` connections.
    boot_manager_lock: Rc<Mutex<()>>,
}

impl Paver for IrisPaver {
    type BootManager = Box<dyn BootManager>;

    async fn create_board_partitions(&self) -> Result<Box<dyn BoardPartitions>, zx::Status> {
        Ok(Box::new(IrisBoardPartitions::new(
            IrisPartitionMapper,
            BOUNCE_VMO_BYTES,
            BOUNCE_VMO_BYTES,
        )?))
    }

    async fn find_boot_manager(&self) -> Result<Self::BootManager, zx::Status> {
        let boot_manager =
            IrisBootManager::from_config(&self.config, Rc::clone(&self.boot_manager_lock)).await?;
        Ok(Box::new(boot_manager))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use block_client::{BlockFifoRequest, BlockFifoResponse, BlockOpcode};
    use fidl_fuchsia_storage_block as fblock;
    use fidl_next_fuchsia_io as fio;
    use fidl_next_fuchsia_paver as fpaver;
    use fuchsia_async as fasync;
    use fuchsia_component::server::ServiceFs;
    use futures::StreamExt as _;
    use paver_core::paver::serve_paver;
    use std::cell::RefCell;
    use std::collections::HashMap;

    const TEST_BLOCK_SIZE: u32 = 512;

    /// RAII guard that unbinds a test path from the process `fdio::Namespace` when dropped.
    struct NamespaceBindGuard(&'static str);

    impl NamespaceBindGuard {
        fn bind(
            path: &'static str,
            dir: fidl::endpoints::ClientEnd<fidl_fuchsia_io::DirectoryMarker>,
        ) -> Self {
            let ns = fdio::Namespace::installed().expect("installed namespace");
            let _ = ns.unbind(path);
            ns.bind(path, dir).expect("bind test namespace path");
            Self(path)
        }
    }

    impl Drop for NamespaceBindGuard {
        fn drop(&mut self) {
            if let Ok(ns) = fdio::Namespace::installed() {
                let _ = ns.unbind(self.0);
            }
        }
    }

    async fn serve_mock_session(
        scope: fasync::ScopeHandle,
        mut stream: fblock::SessionRequestStream,
        data: Rc<Vec<u8>>,
    ) {
        let (server_fifo, client_fifo) =
            zx::Fifo::<BlockFifoRequest, BlockFifoResponse>::create(16)
                .expect("create mock block fifo");
        let mut maybe_client_fifo = Some(client_fifo);
        let vmos: Rc<RefCell<HashMap<u16, zx::Vmo>>> = Rc::default();
        let fifo_vmos = Rc::clone(&vmos);
        scope.spawn_local(async move {
            let mut fifo = fasync::Fifo::from_fifo(server_fifo);
            let (mut reader, mut writer) = fifo.async_io();
            let mut req = BlockFifoRequest::default();
            loop {
                match reader.read_entries(&mut req).await {
                    Ok(n) if n.get() == 1 => {}
                    Err(zx::Status::PEER_CLOSED) => break,
                    Err(err) => panic!("mock block fifo read failed: {err:?}"),
                    _ => unreachable!(),
                }
                let status = match BlockOpcode::from_primitive(req.command.opcode) {
                    Some(BlockOpcode::Read) => {
                        let block_size = TEST_BLOCK_SIZE as usize;
                        let dev_start = req.dev_offset as usize * block_size;
                        let byte_len = req.length as usize * block_size;
                        let vmo_offset = req.vmo_offset * TEST_BLOCK_SIZE as u64;
                        match fifo_vmos.borrow().get(&req.vmoid) {
                            Some(vmo) => match vmo
                                .write(&data[dev_start..dev_start + byte_len], vmo_offset)
                            {
                                Ok(()) => zx::sys::ZX_OK,
                                Err(err) => err.into_raw(),
                            },
                            None => zx::Status::BAD_HANDLE.into_raw(),
                        }
                    }
                    Some(BlockOpcode::CloseVmo) => {
                        fifo_vmos.borrow_mut().remove(&req.vmoid);
                        zx::sys::ZX_OK
                    }
                    _ => zx::Status::NOT_SUPPORTED.into_raw(),
                };
                let resp = BlockFifoResponse {
                    status,
                    reqid: req.reqid,
                    group: req.group,
                    count: 1,
                    ..Default::default()
                };
                if writer.write_entries(std::slice::from_ref(&resp)).await.is_err() {
                    break;
                }
            }
        });

        let mut next_vmo_id = 1u16;
        while let Some(Ok(req)) = stream.next().await {
            match req {
                fblock::SessionRequest::GetFifo { responder } => match maybe_client_fifo.take() {
                    Some(fifo) => {
                        let _ = responder.send(Ok(fifo.downcast()));
                    }
                    None => {
                        let _ = responder.send(Err(zx::Status::NO_RESOURCES.into_raw()));
                    }
                },
                fblock::SessionRequest::AttachVmo { vmo, responder } => {
                    let id = next_vmo_id;
                    next_vmo_id = next_vmo_id.saturating_add(1);
                    vmos.borrow_mut().insert(id, vmo);
                    let _ = responder.send(Ok(&fblock::VmoId { id }));
                }
                fblock::SessionRequest::RegisterKey { responder, .. } => {
                    let _ = responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                }
                fblock::SessionRequest::Close { responder } => {
                    let _ = responder.send(Ok(()));
                    break;
                }
            }
        }
    }

    fn spawn_mock_block_dir(
        scope: &fasync::Scope,
        entry_name: &'static str,
        data: Vec<u8>,
    ) -> fidl::endpoints::ClientEnd<fidl_fuchsia_io::DirectoryMarker> {
        let block_count = (data.len() / TEST_BLOCK_SIZE as usize) as u64;
        let data = Rc::new(data);
        let mut fs = ServiceFs::new_local();
        fs.dir(entry_name).add_fidl_service(|stream: fblock::BlockRequestStream| stream);
        let (dir_client, dir_server) =
            fidl::endpoints::create_endpoints::<fidl_fuchsia_io::DirectoryMarker>();
        fs.serve_connection(dir_server).expect("serve mock block dir");

        let worker_scope = scope.to_handle();
        scope.spawn_local(async move {
            while let Some(mut stream) = fs.next().await {
                let conn_scope = worker_scope.clone();
                let conn_data = Rc::clone(&data);
                worker_scope.spawn_local(async move {
                    while let Some(Ok(req)) = stream.next().await {
                        match req {
                            fblock::BlockRequest::GetInfo { responder } => {
                                let _ = responder.send(Ok(&fblock::BlockInfo {
                                    block_count,
                                    block_size: TEST_BLOCK_SIZE,
                                    max_transfer_size: 1024 * 1024,
                                    flags: fblock::DeviceFlag::empty(),
                                }));
                            }
                            fblock::BlockRequest::OpenSession { session, .. } => {
                                let session_scope = conn_scope.clone();
                                let session_data = Rc::clone(&conn_data);
                                conn_scope.spawn_local(serve_mock_session(
                                    session_scope,
                                    session.into_stream(),
                                    session_data,
                                ));
                            }
                            _ => {}
                        }
                    }
                });
            }
        });
        dir_client
    }

    fn spawn_iris_paver(
        config: paver_core::PaverConfig,
    ) -> (fasync::Scope, fidl_next::Client<fpaver::Paver>) {
        let scope = fasync::Scope::new_with_name("test");
        let paver_impl = new_paver(config);
        let (paver_client, paver_server) = fidl_next::fuchsia::create_channel::<fpaver::Paver>();
        let scope_handle = scope.to_handle();
        scope.spawn_local(async move {
            serve_paver(paver_impl, paver_server, scope_handle).await.expect("serve_paver");
        });
        (scope, paver_client.spawn())
    }

    #[fuchsia::test]
    async fn test_find_boot_manager_missing_slot_config_epitaph() {
        let (scope, paver_client) = spawn_iris_paver(paver_core::PaverConfig::default());

        let (boot_manager_client, boot_manager_server) =
            fidl_next::fuchsia::create_channel::<fpaver::BootManager>();
        let boot_manager_client = boot_manager_client.spawn();
        paver_client.find_boot_manager(boot_manager_server).await.expect("find_boot_manager send");

        assert!(matches!(
            boot_manager_client.query_current_configuration().await,
            Err(fidl_next::Error::Protocol(fidl_next::ProtocolError::PeerClosedWithEpitaph(
                epitaph
            ))) if zx::Status::err_from_raw(epitaph) == zx::Status::NOT_SUPPORTED
        ));

        drop(paver_client);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_find_boot_manager_missing_block_dir_epitaph() {
        let config = paver_core::PaverConfig {
            android_boot_slot_suffix: "_a".to_string(),
            ..paver_core::PaverConfig::default()
        };
        let (scope, paver_client) = spawn_iris_paver(config);

        let (boot_manager_client, boot_manager_server) =
            fidl_next::fuchsia::create_channel::<fpaver::BootManager>();
        let boot_manager_client = boot_manager_client.spawn();
        paver_client.find_boot_manager(boot_manager_server).await.expect("find_boot_manager send");

        assert!(matches!(
            boot_manager_client.query_current_configuration().await,
            Err(fidl_next::Error::Protocol(fidl_next::ProtocolError::PeerClosedWithEpitaph(
                epitaph
            ))) if zx::Status::err_from_raw(epitaph) == zx::Status::NOT_FOUND
        ));

        drop(paver_client);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_open_partition_io_rejects_unsupported_partition() {
        let (scope, paver_client) = spawn_iris_paver(paver_core::PaverConfig::default());

        let (dir_client, _dir_server) = fidl_next::fuchsia::create_channel::<fio::Directory>();
        let (partition_io_client, partition_io_server) =
            fidl_next::fuchsia::create_channel::<fpaver::PartitionIo>();
        let partition_io_client = partition_io_client.spawn();
        assert_eq!(
            paver_client
                .open_partition_io(dir_client, partition_io_server)
                .await
                .expect("open_partition_io"),
            Ok(())
        );
        assert_eq!(
            partition_io_client
                .read_partition("recovery_zbi_r", 0, 512)
                .await
                .expect("fidl call")
                .map(|_| ()),
            Err(zx::Status::NOT_SUPPORTED)
        );

        drop(partition_io_client);
        drop(paver_client);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_open_partition_io_reads_zircon_a_from_boot_a() {
        let (scope, paver_client) = spawn_iris_paver(paver_core::PaverConfig::default());

        let expected = vec![0x5au8; 8 * TEST_BLOCK_SIZE as usize];
        let dir_client = fidl_next::ClientEnd::<fio::Directory>::from_untyped(
            spawn_mock_block_dir(&scope, "boot_a", expected.clone()).into_channel(),
        );
        let (partition_io_client, partition_io_server) =
            fidl_next::fuchsia::create_channel::<fpaver::PartitionIo>();
        let partition_io_client = partition_io_client.spawn();
        assert_eq!(
            paver_client
                .open_partition_io(dir_client, partition_io_server)
                .await
                .expect("open_partition_io"),
            Ok(())
        );
        let resp = partition_io_client
            .read_partition("zircon_a", 0, TEST_BLOCK_SIZE as u64)
            .await
            .expect("fidl call")
            .expect("read zircon_a");
        let mut actual = vec![0u8; TEST_BLOCK_SIZE as usize];
        resp.payload.read(&mut actual, 0).expect("read vmo");
        assert_eq!(actual, expected[..TEST_BLOCK_SIZE as usize]);

        drop(partition_io_client);
        drop(paver_client);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_find_data_sink_reads_kernel_a_from_block_ota() {
        let (scope, paver_client) = spawn_iris_paver(paver_core::PaverConfig::default());

        let expected = vec![0x3cu8; 8 * TEST_BLOCK_SIZE as usize];
        let ota_dir = spawn_mock_block_dir(&scope, "boot_a", expected.clone());
        let _ota_guard = NamespaceBindGuard::bind("/block/ota", ota_dir);

        let (data_sink_client, data_sink_server) =
            fidl_next::fuchsia::create_channel::<fpaver::DataSink>();
        let data_sink_client = data_sink_client.spawn();
        paver_client.find_data_sink(data_sink_server).await.expect("find_data_sink send");

        let resp = data_sink_client
            .read_asset(fpaver::Configuration::A, fpaver::Asset::Kernel)
            .await
            .expect("read_asset fidl")
            .expect("read_asset ok");
        assert_eq!(resp.asset.size, expected.len() as u64);
        let mut actual = vec![0u8; expected.len()];
        resp.asset.vmo.read(&mut actual, 0).expect("read asset vmo");
        assert_eq!(actual, expected);

        drop(data_sink_client);
        drop(paver_client);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_find_sysconfig_not_supported_epitaph() {
        let (scope, paver_client) = spawn_iris_paver(paver_core::PaverConfig::default());

        let (sysconfig_client, sysconfig_server) =
            fidl_next::fuchsia::create_channel::<fpaver::Sysconfig>();
        let sysconfig_client = sysconfig_client.spawn();
        paver_client.find_sysconfig(sysconfig_server).await.expect("find_sysconfig send");

        assert!(matches!(
            sysconfig_client.get_partition_size().await,
            Err(fidl_next::Error::Protocol(fidl_next::ProtocolError::PeerClosedWithEpitaph(
                epitaph
            ))) if zx::Status::err_from_raw(epitaph) == zx::Status::NOT_SUPPORTED
        ));

        drop(paver_client);
        scope.cancel().await;
    }
}
