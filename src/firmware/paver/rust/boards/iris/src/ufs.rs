// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! UFS `bBootLunEn` boot-slot controller for Iris.

use crate::devinfo::SlotIndex;
use fidl_fuchsia_hardware_ufs as fufs;
use fuchsia_component::client::Service;

/// UFS `bBootLunEn` attribute value selecting Boot LUN A (slot A) per the JEDEC UFS specification.
const UFS_BOOT_LUN_A: u32 = 1;

/// UFS `bBootLunEn` attribute value selecting Boot LUN B (slot B) per the JEDEC UFS specification.
const UFS_BOOT_LUN_B: u32 = 2;

fn boot_lun_en_attribute() -> fufs::Attribute {
    fufs::Attribute {
        type_: Some(fufs::AttributeType::BootLunEn),
        identifier: Some(fufs::Identifier {
            index: Some(0),
            selector: Some(0),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn ufs_boot_lun_for_slot(slot: SlotIndex) -> u32 {
    match slot {
        SlotIndex::A => UFS_BOOT_LUN_A,
        SlotIndex::B => UFS_BOOT_LUN_B,
    }
}

fn fidl_to_status(err: &fidl::Error) -> zx::Status {
    match err {
        fidl::Error::ClientChannelClosed { epitaph, .. } => {
            Result::<(), zx::Status>::from(*epitaph).err().unwrap_or(zx::Status::PEER_CLOSED)
        }
        _ => zx::Status::INTERNAL,
    }
}

fn enumerate_err_to_status(err: &fuchsia_fs::directory::EnumerateError) -> zx::Status {
    match err {
        fuchsia_fs::directory::EnumerateError::Fidl(_, fidl_err) => fidl_to_status(fidl_err),
        fuchsia_fs::directory::EnumerateError::Rewind(status)
        | fuchsia_fs::directory::EnumerateError::ReadDirents(status) => *status,
        fuchsia_fs::directory::EnumerateError::Timeout => zx::Status::TIMED_OUT,
        _ => zx::Status::INTERNAL,
    }
}

/// Controls the active boot LUN attribute (`bBootLunEn`) on the UFS storage controller.
#[allow(async_fn_in_trait)]
pub trait UfsBootLunController {
    /// Queries the currently configured hardware boot LUN (`bBootLunEn`), returning `Ok(None)` if
    /// the attribute holds a non-slot value (for example, `0` when boot LUN is disabled).
    ///
    /// # Errors
    ///
    /// - Returns `Err(zx::Status::NOT_FOUND)` if the UFS service or instance cannot be found.
    /// - Returns `Err(zx::Status::BAD_STATE)` if multiple UFS instances exist or the UFS read
    ///   fails with a query error.
    /// - Propagates the channel epitaph (or `Err(zx::Status::PEER_CLOSED)`) if the UFS channel
    ///   closes, or returns `Err(zx::Status::INTERNAL)` on other service or FIDL transport errors.
    async fn active_slot(&self) -> Result<Option<SlotIndex>, zx::Status>;

    /// Updates the UFS `bBootLunEn` attribute to boot from the LUN corresponding to `slot`.
    ///
    /// # Errors
    ///
    /// - Returns `Err(zx::Status::NOT_FOUND)` if the UFS service or instance cannot be found.
    /// - Returns `Err(zx::Status::BAD_STATE)` if multiple UFS instances exist or the UFS write
    ///   fails with a query error.
    /// - Propagates the channel epitaph (or `Err(zx::Status::PEER_CLOSED)`) if the UFS channel
    ///   closes, or returns `Err(zx::Status::INTERNAL)` on other service or FIDL transport errors.
    async fn set_active_slot(&self, slot: SlotIndex) -> Result<(), zx::Status>;
}

/// [`UfsBootLunController`] backed by `fuchsia.hardware.ufs.Service` in the component namespace.
#[derive(Debug, Default)]
pub struct ServiceUfsBootLunController;

impl ServiceUfsBootLunController {
    async fn open_ufs_proxy_from_service(
        service: Service<fufs::ServiceMarker>,
    ) -> Result<fufs::UfsProxy, zx::Status> {
        let mut instances = service.enumerate().await.map_err(|err| {
            log::error!(err:?; "Failed to enumerate fuchsia.hardware.ufs.Service");
            err.downcast_ref::<fuchsia_fs::directory::EnumerateError>()
                .map(enumerate_err_to_status)
                .unwrap_or(zx::Status::INTERNAL)
        })?;
        if instances.len() > 1 {
            log::error!(
                count = instances.len();
                "Expected single UFS service instance but found multiple"
            );
            return Err(zx::Status::BAD_STATE);
        }
        let Some(instance) = instances.pop() else {
            log::error!("Failed to find UFS service instance");
            return Err(zx::Status::NOT_FOUND);
        };
        instance.connect_to_device().map_err(|err| {
            log::error!(err:?; "Failed to connect to UFS device protocol");
            zx::Status::INTERNAL
        })
    }

    async fn open_ufs_proxy() -> Result<fufs::UfsProxy, zx::Status> {
        let service = Service::open(fufs::ServiceMarker).map_err(|err| {
            log::error!(err:?; "Failed to open fuchsia.hardware.ufs.Service");
            zx::Status::NOT_FOUND
        })?;
        Self::open_ufs_proxy_from_service(service).await
    }
}

async fn active_slot_with_proxy(
    ufs_proxy: &fufs::UfsProxy,
) -> Result<Option<SlotIndex>, zx::Status> {
    let attr = boot_lun_en_attribute();
    let read_res = ufs_proxy.read_attribute(&attr).await.map_err(|err| {
        log::error!(err:?; "Failed to read BOOT_LUN_EN attribute (FIDL error)");
        fidl_to_status(&err)
    })?;
    let boot_lun = read_res.map_err(|query_err| {
        log::error!(query_err:?; "Failed to read BOOT_LUN_EN attribute (Query error)");
        zx::Status::BAD_STATE
    })?;
    match boot_lun {
        UFS_BOOT_LUN_A => {
            log::info!("BOOT_LUN_EN active slot: SLOT_A");
            Ok(Some(SlotIndex::A))
        }
        UFS_BOOT_LUN_B => {
            log::info!("BOOT_LUN_EN active slot: SLOT_B");
            Ok(Some(SlotIndex::B))
        }
        _ => {
            log::warn!(boot_lun; "Unexpected BOOT_LUN_EN value");
            Ok(None)
        }
    }
}

async fn set_active_slot_with_proxy(
    ufs_proxy: &fufs::UfsProxy,
    slot: SlotIndex,
) -> Result<(), zx::Status> {
    let attr = boot_lun_en_attribute();
    let write_res =
        ufs_proxy.write_attribute(&attr, ufs_boot_lun_for_slot(slot)).await.map_err(|err| {
            log::error!(err:?; "Failed to write bBootLunEn attribute (FIDL error)");
            fidl_to_status(&err)
        })?;
    write_res.map_err(|query_err| {
        log::error!(query_err:?; "Failed to write bBootLunEn attribute (Query error)");
        zx::Status::BAD_STATE
    })?;

    log::info!(slot:?; "Successfully set active slot in UFS bBootLunEn attribute");
    Ok(())
}

impl UfsBootLunController for ServiceUfsBootLunController {
    async fn active_slot(&self) -> Result<Option<SlotIndex>, zx::Status> {
        let ufs_proxy = Self::open_ufs_proxy().await?;
        active_slot_with_proxy(&ufs_proxy).await
    }

    async fn set_active_slot(&self, slot: SlotIndex) -> Result<(), zx::Status> {
        let ufs_proxy = Self::open_ufs_proxy().await?;
        set_active_slot_with_proxy(&ufs_proxy, slot).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::{Responder as _, ServiceMarker as _};
    use fidl_fuchsia_io as fio;
    use fuchsia_async as fasync;
    use fuchsia_component::server::ServiceFs;
    use futures::{StreamExt as _, TryStreamExt as _};

    fn assert_boot_lun_en_attr(attr: &fufs::Attribute) {
        assert_eq!(attr.type_, Some(fufs::AttributeType::BootLunEn));
        let id = attr.identifier.as_ref().expect("identifier present");
        assert_eq!(id.index, Some(0));
        assert_eq!(id.selector, Some(0));
    }

    async fn expect_read_boot_lun_en(
        stream: &mut fufs::UfsRequestStream,
        response: Result<u32, fufs::QueryErrorCode>,
    ) {
        let fufs::UfsRequest::ReadAttribute { attr, responder } =
            stream.try_next().await.unwrap().unwrap()
        else {
            panic!("Expected ReadAttribute");
        };
        assert_boot_lun_en_attr(&attr);
        responder.send(response).unwrap();
    }

    async fn expect_write_boot_lun_en(
        stream: &mut fufs::UfsRequestStream,
        expected_value: u32,
        response: Result<(), fufs::QueryErrorCode>,
    ) {
        let fufs::UfsRequest::WriteAttribute { attr, value, responder } =
            stream.try_next().await.unwrap().unwrap()
        else {
            panic!("Expected WriteAttribute");
        };
        assert_boot_lun_en_attr(&attr);
        assert_eq!(value, expected_value);
        responder.send(response).unwrap();
    }

    #[fuchsia::test]
    async fn test_active_slot_reads_slot_a_and_slot_b() {
        let scope = fasync::Scope::new_with_name("ufs_read_slots");
        let (proxy, mut stream) = fidl::endpoints::create_proxy_and_stream::<fufs::UfsMarker>();

        scope.spawn(async move {
            expect_read_boot_lun_en(&mut stream, Ok(UFS_BOOT_LUN_A)).await;
            expect_read_boot_lun_en(&mut stream, Ok(UFS_BOOT_LUN_B)).await;
        });

        assert_eq!(active_slot_with_proxy(&proxy).await, Ok(Some(SlotIndex::A)));
        assert_eq!(active_slot_with_proxy(&proxy).await, Ok(Some(SlotIndex::B)));

        drop(proxy);
        scope.join().await;
    }

    #[fuchsia::test]
    async fn test_active_slot_unknown_value_returns_none() {
        let scope = fasync::Scope::new_with_name("ufs_read_unknown");
        let (proxy, mut stream) = fidl::endpoints::create_proxy_and_stream::<fufs::UfsMarker>();

        scope.spawn(async move {
            // Boot LUN disabled (0) or unexpected value.
            expect_read_boot_lun_en(&mut stream, Ok(0)).await;
        });

        assert_eq!(active_slot_with_proxy(&proxy).await, Ok(None));

        drop(proxy);
        scope.join().await;
    }

    #[fuchsia::test]
    async fn test_active_slot_query_error_returns_bad_state() {
        let scope = fasync::Scope::new_with_name("ufs_read_query_err");
        let (proxy, mut stream) = fidl::endpoints::create_proxy_and_stream::<fufs::UfsMarker>();

        scope.spawn(async move {
            expect_read_boot_lun_en(&mut stream, Err(fufs::QueryErrorCode::GeneralFailure)).await;
        });

        assert_eq!(active_slot_with_proxy(&proxy).await, Err(zx::Status::BAD_STATE));

        drop(proxy);
        scope.join().await;
    }

    #[fuchsia::test]
    async fn test_active_slot_peer_closed_returns_peer_closed() {
        let (proxy, server_end) = fidl::endpoints::create_proxy::<fufs::UfsMarker>();
        drop(server_end);
        assert_eq!(active_slot_with_proxy(&proxy).await, Err(zx::Status::PEER_CLOSED));
    }

    #[fuchsia::test]
    async fn test_active_slot_epitaph_propagates_status() {
        let scope = fasync::Scope::new_with_name("ufs_read_epitaph");
        let (proxy, mut stream) = fidl::endpoints::create_proxy_and_stream::<fufs::UfsMarker>();

        scope.spawn(async move {
            let fufs::UfsRequest::ReadAttribute { attr, responder } =
                stream.try_next().await.unwrap().unwrap()
            else {
                panic!("Expected ReadAttribute");
            };
            assert_boot_lun_en_attr(&attr);
            responder.control_handle().shutdown_with_epitaph(zx::Status::UNAVAILABLE);
        });

        assert_eq!(active_slot_with_proxy(&proxy).await, Err(zx::Status::UNAVAILABLE));

        drop(proxy);
        scope.join().await;
    }

    #[fuchsia::test]
    async fn test_set_active_slot_writes_slot_a_and_slot_b() {
        let scope = fasync::Scope::new_with_name("ufs_write_slots");
        let (proxy, mut stream) = fidl::endpoints::create_proxy_and_stream::<fufs::UfsMarker>();

        scope.spawn(async move {
            expect_write_boot_lun_en(&mut stream, UFS_BOOT_LUN_B, Ok(())).await;
            expect_write_boot_lun_en(&mut stream, UFS_BOOT_LUN_A, Ok(())).await;
        });

        assert_eq!(set_active_slot_with_proxy(&proxy, SlotIndex::B).await, Ok(()));
        assert_eq!(set_active_slot_with_proxy(&proxy, SlotIndex::A).await, Ok(()));

        drop(proxy);
        scope.join().await;
    }

    #[fuchsia::test]
    async fn test_set_active_slot_query_error_returns_bad_state() {
        let scope = fasync::Scope::new_with_name("ufs_write_query_err");
        let (proxy, mut stream) = fidl::endpoints::create_proxy_and_stream::<fufs::UfsMarker>();

        scope.spawn(async move {
            expect_write_boot_lun_en(
                &mut stream,
                UFS_BOOT_LUN_A,
                Err(fufs::QueryErrorCode::GeneralFailure),
            )
            .await;
        });

        assert_eq!(
            set_active_slot_with_proxy(&proxy, SlotIndex::A).await,
            Err(zx::Status::BAD_STATE)
        );

        drop(proxy);
        scope.join().await;
    }

    #[fuchsia::test]
    async fn test_set_active_slot_peer_closed_returns_peer_closed() {
        let (proxy, server_end) = fidl::endpoints::create_proxy::<fufs::UfsMarker>();
        drop(server_end);
        assert_eq!(
            set_active_slot_with_proxy(&proxy, SlotIndex::B).await,
            Err(zx::Status::PEER_CLOSED)
        );
    }

    #[fuchsia::test]
    async fn test_set_active_slot_epitaph_propagates_status() {
        let scope = fasync::Scope::new_with_name("ufs_write_epitaph");
        let (proxy, mut stream) = fidl::endpoints::create_proxy_and_stream::<fufs::UfsMarker>();

        scope.spawn(async move {
            let fufs::UfsRequest::WriteAttribute { attr, value, responder } =
                stream.try_next().await.unwrap().unwrap()
            else {
                panic!("Expected WriteAttribute");
            };
            assert_boot_lun_en_attr(&attr);
            assert_eq!(value, UFS_BOOT_LUN_B);
            responder.control_handle().shutdown_with_epitaph(zx::Status::UNAVAILABLE);
        });

        assert_eq!(
            set_active_slot_with_proxy(&proxy, SlotIndex::B).await,
            Err(zx::Status::UNAVAILABLE)
        );

        drop(proxy);
        scope.join().await;
    }

    #[fuchsia::test]
    async fn test_open_ufs_proxy_missing_service_dir_returns_not_found() {
        let scope = fasync::Scope::new_with_name("ufs_svc_missing");
        let mut fs = ServiceFs::new();
        let (dir_proxy, dir_server) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        fs.serve_connection(dir_server).unwrap();
        scope.spawn(fs.collect::<()>());

        let service = Service::open_from_dir(&dir_proxy, fufs::ServiceMarker).unwrap();
        assert_eq!(
            ServiceUfsBootLunController::open_ufs_proxy_from_service(service).await.err(),
            Some(zx::Status::NOT_FOUND)
        );
        drop(dir_proxy);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_open_ufs_proxy_empty_service_dir_returns_not_found() {
        let scope = fasync::Scope::new_with_name("ufs_svc_empty");
        let mut fs = ServiceFs::new();
        let _ = fs.dir(fufs::ServiceMarker::SERVICE_NAME);
        let (dir_proxy, dir_server) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        fs.serve_connection(dir_server).unwrap();
        scope.spawn(fs.collect::<()>());

        let service = Service::open_from_dir(&dir_proxy, fufs::ServiceMarker).unwrap();
        assert_eq!(
            ServiceUfsBootLunController::open_ufs_proxy_from_service(service).await.err(),
            Some(zx::Status::NOT_FOUND)
        );
        drop(dir_proxy);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_open_ufs_proxy_multiple_instances_returns_bad_state() {
        let scope = fasync::Scope::new_with_name("ufs_svc_multiple");
        let mut fs = ServiceFs::new();
        fs.add_fidl_service_instance("inst0", |_: fufs::ServiceRequest| ());
        fs.add_fidl_service_instance("inst1", |_: fufs::ServiceRequest| ());
        let (dir_proxy, dir_server) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        fs.serve_connection(dir_server).unwrap();
        scope.spawn(fs.collect::<()>());

        let service = Service::open_from_dir(&dir_proxy, fufs::ServiceMarker).unwrap();
        assert_eq!(
            ServiceUfsBootLunController::open_ufs_proxy_from_service(service).await.err(),
            Some(zx::Status::BAD_STATE)
        );
        drop(dir_proxy);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_open_ufs_proxy_single_instance_reads_and_writes_boot_lun_en() {
        let scope = fasync::Scope::new_with_name("ufs_svc_single");
        let mut fs = ServiceFs::new();
        fs.add_fidl_service_instance("default", |req: fufs::ServiceRequest| req);
        let (dir_proxy, dir_server) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        fs.serve_connection(dir_server).unwrap();
        scope.spawn(async move {
            fs.for_each_concurrent(None, |fufs::ServiceRequest::Device(mut stream)| async move {
                expect_read_boot_lun_en(&mut stream, Ok(UFS_BOOT_LUN_A)).await;
                expect_write_boot_lun_en(&mut stream, UFS_BOOT_LUN_B, Ok(())).await;
            })
            .await;
        });

        let service = Service::open_from_dir(&dir_proxy, fufs::ServiceMarker).unwrap();
        let ufs_proxy = ServiceUfsBootLunController::open_ufs_proxy_from_service(service)
            .await
            .expect("single UFS service instance connects");
        assert_eq!(active_slot_with_proxy(&ufs_proxy).await, Ok(Some(SlotIndex::A)));
        assert_eq!(set_active_slot_with_proxy(&ufs_proxy, SlotIndex::B).await, Ok(()));
        drop(ufs_proxy);
        drop(dir_proxy);
        scope.cancel().await;
    }
}
