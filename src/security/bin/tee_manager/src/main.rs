// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "128"]

mod config;
mod device_server;
mod provider_server;

use crate::config::Config;
use crate::device_server::{serve_application_passthrough, serve_device_info_passthrough};
use anyhow::{Context as _, Error, format_err};
use fidl::endpoints::{DiscoverableProtocolMarker as _, ServerEnd};
use fidl_fuchsia_hardware_tee::{DeviceConnectorProxy, ServiceMarker};
use fidl_fuchsia_tee::{self as fuchsia_tee, DeviceInfoMarker};
use fuchsia_async::{MonotonicDuration, TimeoutExt as _};
use fuchsia_component::client::Service;
use fuchsia_component::server::ServiceFs;
use futures::channel::oneshot;
use futures::prelude::*;
use futures::stream::FusedStream;
use futures::{select, select_biased};
use uuid::Uuid;

const TEE_DEVICE_WAIT_TIMEOUT: MonotonicDuration = MonotonicDuration::from_seconds(5);

enum IncomingRequest {
    Application(ServerEnd<fuchsia_tee::ApplicationMarker>, fuchsia_tee::Uuid),
    DeviceInfo(ServerEnd<fuchsia_tee::DeviceInfoMarker>),
}

#[fuchsia::main(logging_tags = ["tee_manager"])]
async fn main() -> Result<(), Error> {
    let service =
        Service::open(ServiceMarker).context("Failed to open fuchsia.hardware.tee.Service")?;
    let dev_connector_proxy = connect_to_tee_service(service).await?;

    let mut fs = ServiceFs::new_local();
    fs.dir("svc").add_service_at(DeviceInfoMarker::PROTOCOL_NAME, |channel| {
        Some(IncomingRequest::DeviceInfo(ServerEnd::new(channel)))
    });

    match Config::from_file() {
        Ok(config) => {
            for app_uuid in config.application_uuids {
                let service_name = format!("fuchsia.tee.Application.{}", app_uuid.as_hyphenated());
                log::debug!("Serving {}", service_name);
                let fidl_uuid = uuid_to_fuchsia_tee_uuid(&app_uuid);
                fs.dir("svc").add_service_at(service_name, move |channel| {
                    Some(IncomingRequest::Application(ServerEnd::new(channel), fidl_uuid))
                });
            }
        }
        Err(error) => log::warn!("Unable to serve applications: {:?}", error),
    }

    fs.take_and_serve_directory_handle()?;

    serve(dev_connector_proxy, fs.fuse()).await
}

async fn serve(
    dev_connector_proxy: DeviceConnectorProxy,
    service_stream: impl Stream<Item = IncomingRequest> + FusedStream + Unpin,
) -> Result<(), Error> {
    let mut device_fut = dev_connector_proxy.take_event_stream().into_future();
    let mut service_fut =
        service_stream.for_each_concurrent(None, |request: IncomingRequest| async {
            match request {
                IncomingRequest::Application(channel, uuid) => {
                    log::trace!("Connecting application: {:?}", uuid);
                    serve_application_passthrough(uuid, dev_connector_proxy.clone(), channel).await
                }
                IncomingRequest::DeviceInfo(channel) => {
                    serve_device_info_passthrough(dev_connector_proxy.clone(), channel).await
                }
            }
            .unwrap_or_else(|e| log::error!("{:?}", e));
        });

    select! {
        service_result = service_fut => Ok(service_result),
        _ = device_fut => Err(format_err!("TEE DeviceConnector closed unexpectedly")),
    }
}

async fn connect_to_tee_service(
    service: Service<ServiceMarker>,
) -> Result<DeviceConnectorProxy, Error> {
    let (idle_tx, mut idle_rx) = oneshot::channel();
    let mut stream = std::pin::pin!(
        service
            .watch()
            .await
            .context("Failed to watch fuchsia.hardware.tee.Service")?
            .with_idle_signal(idle_tx)
    );

    let mut instance = None;
    loop {
        select_biased! {
            res = &mut idle_rx => {
                let () = res.map_err(|_| {
                    format_err!("fuchsia.hardware.tee.Service watcher closed before IDLE")
                })?;
                break;
            }
            next = stream.next() => match next {
                Some(Ok(found)) => {
                    if instance.replace(found).is_some() {
                        // Cannot handle more than one TEE device.
                        // If this becomes supported, Manager will need to provide a method for
                        // clients to enumerate and select a device to connect to.
                        return Err(format_err!(
                            "Found more than 1 TEE device - this is currently not supported"
                        ));
                    }
                }
                Some(Err(err)) => {
                    return Err(err).context("Failed reading fuchsia.hardware.tee.Service");
                }
                None => {
                    return Err(format_err!(
                        "fuchsia.hardware.tee.Service directory was removed"
                    ));
                }
            },
        }
    }

    let instance = match instance {
        Some(instance) => instance,
        None => stream
            .try_next()
            .map(|res| res.context("Failed waiting for fuchsia.hardware.tee.Service"))
            .on_timeout(TEE_DEVICE_WAIT_TIMEOUT, || Err(format_err!("No TEE devices found")))
            .await?
            .ok_or_else(|| {
                format_err!("fuchsia.hardware.tee.Service watcher closed without a TEE device")
            })?,
    };

    instance.connect_to_device_connector().context("Failed to connect to TEE DeviceConnectorProxy")
}

/// Converts a `uuid::Uuid` to a `fidl_fuchsia_tee::Uuid`.
fn uuid_to_fuchsia_tee_uuid(uuid: &Uuid) -> fuchsia_tee::Uuid {
    let (time_low, time_mid, time_hi_and_version, clock_seq_and_node) = uuid.as_fields();

    fuchsia_tee::Uuid {
        time_low,
        time_mid,
        time_hi_and_version,
        clock_seq_and_node: *clock_seq_and_node,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::{Error, endpoints};
    use fidl_fuchsia_hardware_tee::{
        DeviceConnectorMarker, DeviceConnectorRequest, DeviceConnectorRequestStream,
    };
    use fidl_fuchsia_io as fio;
    use fidl_fuchsia_tee::ApplicationMarker;
    use fidl_fuchsia_tee_manager::ProviderProxy;
    use fuchsia_async as fasync;
    use futures::channel::mpsc;
    use std::sync::Arc;
    use std::task::Poll;
    use vfs::directory::helper::DirectlyMutable as _;
    use zx_status::Status;

    fn spawn_device_connector<F>(
        request_handler: impl Fn(DeviceConnectorRequest) -> F + 'static,
    ) -> DeviceConnectorProxy
    where
        F: Future,
    {
        let (proxy, mut stream) = endpoints::create_proxy_and_stream::<DeviceConnectorMarker>();

        fasync::Task::local(async move {
            while let Some(request) = stream.try_next().await.unwrap() {
                request_handler(request).await;
            }
        })
        .detach();

        proxy
    }

    fn get_storage(provider_proxy: &ProviderProxy) -> fio::DirectoryProxy {
        let (client_end, server_end) = endpoints::create_endpoints::<fio::DirectoryMarker>();
        assert!(provider_proxy.request_persistent_storage(server_end).is_ok());
        client_end.into_proxy()
    }

    fn assert_closed_with_status(error: Error, expected: Result<(), Status>) {
        match error {
            Error::ClientChannelClosed { epitaph: s, .. } => assert_eq!(s, expected),
            other => panic!("expected ClientChannelClosed, got {other:?}"),
        }
    }

    async fn assert_is_valid_storage(storage_proxy: &fio::DirectoryProxy) {
        assert_eq!(
            storage_proxy.query().await.unwrap(),
            fio::DirectoryMarker::PROTOCOL_NAME.as_bytes()
        );
    }

    #[fuchsia::test]
    async fn connect_to_application() {
        let app_uuid = uuid_to_fuchsia_tee_uuid(
            &Uuid::parse_str("8aaaf200-2450-11e4-abe2-0002a5d5c51b").unwrap(),
        );

        let dev_connector = spawn_device_connector(move |request| async move {
            match request {
                DeviceConnectorRequest::ConnectToApplication {
                    application_uuid,
                    service_provider,
                    application_request,
                    control_handle: _,
                } => {
                    assert_eq!(application_uuid, app_uuid);
                    assert!(service_provider.is_some());
                    assert!(!application_request.channel().is_invalid());

                    let provider_proxy = service_provider.unwrap().into_proxy();

                    assert_is_valid_storage(&get_storage(&provider_proxy)).await;

                    application_request
                        .close_with_epitaph(Ok(()))
                        .expect("Unable to close tee_request");
                }
                _ => {
                    assert!(false);
                }
            }
        });

        let (mut sender, receiver) = mpsc::channel::<IncomingRequest>(1);

        fasync::Task::local(async move {
            let result = serve(dev_connector, receiver.fuse()).await;
            assert!(result.is_ok(), "{}", result.unwrap_err());
        })
        .detach();

        let (app_client, app_server) = endpoints::create_endpoints::<ApplicationMarker>();

        let app_proxy = app_client.into_proxy();
        sender
            .try_send(IncomingRequest::Application(app_server, app_uuid))
            .expect("Unable to send Application Request");

        let (result, _) = app_proxy.take_event_stream().into_future().await;
        assert_closed_with_status(result.unwrap().unwrap_err(), Ok(()));
    }

    #[fuchsia::test]
    async fn connect_to_device_info() {
        let dev_connector = spawn_device_connector(|request| async move {
            match request {
                DeviceConnectorRequest::ConnectToDeviceInfo {
                    device_info_request,
                    control_handle: _,
                } => {
                    assert!(!device_info_request.channel().is_invalid());
                    device_info_request
                        .close_with_epitaph(Ok(()))
                        .expect("Unable to close device_info_request");
                }
                _ => {
                    assert!(false);
                }
            }
        });

        let (mut sender, receiver) = mpsc::channel::<IncomingRequest>(1);

        fasync::Task::local(async move {
            let result = serve(dev_connector, receiver.fuse()).await;
            assert!(result.is_ok(), "{}", result.unwrap_err());
        })
        .detach();

        let (device_info_client, device_info_server) =
            endpoints::create_endpoints::<DeviceInfoMarker>();

        let device_info_proxy = device_info_client.into_proxy();

        sender
            .try_send(IncomingRequest::DeviceInfo(device_info_server))
            .expect("Unable to send DeviceInfo Request");

        let (result, _) = device_info_proxy.take_event_stream().into_future().await;
        assert_closed_with_status(result.unwrap().unwrap_err(), Ok(()));
    }

    #[fuchsia::test]
    async fn tee_device_closed() {
        let (dev_connector_proxy, dev_connector_server) =
            fidl::endpoints::create_proxy::<DeviceConnectorMarker>();
        let (_sender, receiver) = mpsc::channel::<IncomingRequest>(1);

        dev_connector_server
            .close_with_epitaph(Status::PEER_CLOSED)
            .expect("Could not close DeviceConnector ServerEnd");
        let result = serve(dev_connector_proxy, receiver.fuse()).await;
        assert!(result.is_err());
    }

    fn make_tee_service_entry() -> Arc<vfs::directory::immutable::Simple> {
        vfs::pseudo_directory! {
            "device_connector" => vfs::service::host(
                |mut stream: DeviceConnectorRequestStream| async move {
                    while let Some(Ok(request)) = stream.next().await {
                        match request {
                            DeviceConnectorRequest::ConnectToDeviceInfo {
                                device_info_request,
                                control_handle: _,
                            } => {
                                device_info_request
                                    .close_with_epitaph(Ok(()))
                                    .expect("Unable to close device_info_request");
                            }
                            other => panic!("Unexpected request: {other:?}"),
                        }
                    }
                },
            ),
        }
    }

    async fn assert_device_info_connects(dev_connector: &DeviceConnectorProxy) {
        let (device_info_proxy, device_info_server) = endpoints::create_proxy::<DeviceInfoMarker>();
        dev_connector.connect_to_device_info(device_info_server).expect("connect_to_device_info");
        let (result, _) = device_info_proxy.take_event_stream().into_future().await;
        assert_closed_with_status(result.unwrap().unwrap_err(), Ok(()));
    }

    #[fuchsia::test]
    async fn connect_to_tee_service_single_instance() {
        let scope = vfs::execution_scope::ExecutionScope::new();
        let service_dir = vfs::pseudo_directory! {
            "default" => make_tee_service_entry(),
        };
        let dir_proxy = vfs::directory::serve_read_only(service_dir, scope.clone());
        let service = Service::from_service_dir_proxy(dir_proxy, ServiceMarker);
        let dev_connector = connect_to_tee_service(service).await.expect("connect_to_tee_service");

        assert_device_info_connects(&dev_connector).await;

        drop(dev_connector);
        scope.shutdown();
        scope.wait().await;
    }

    #[fuchsia::test]
    async fn connect_to_tee_service_multiple_instances() {
        let scope = vfs::execution_scope::ExecutionScope::new();
        let service_dir = vfs::pseudo_directory! {
            "0" => vfs::pseudo_directory! {
                "device_connector" => vfs::service::host(
                    |_stream: DeviceConnectorRequestStream| async {},
                ),
            },
            "1" => vfs::pseudo_directory! {
                "device_connector" => vfs::service::host(
                    |_stream: DeviceConnectorRequestStream| async {},
                ),
            },
        };
        let dir_proxy = vfs::directory::serve_read_only(service_dir, scope.clone());
        let service = Service::from_service_dir_proxy(dir_proxy, ServiceMarker);
        let err = connect_to_tee_service(service).await.unwrap_err();
        assert!(
            err.to_string().contains("Found more than 1 TEE device"),
            "unexpected error: {err}"
        );

        scope.shutdown();
        scope.wait().await;
    }

    #[fuchsia::test]
    fn connect_to_tee_service_waits_for_instance() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let scope = vfs::execution_scope::ExecutionScope::new();
        let service_dir = vfs::directory::immutable::simple();
        let dir_proxy = vfs::directory::serve_read_only(service_dir.clone(), scope.clone());
        let service = Service::from_service_dir_proxy(dir_proxy, ServiceMarker);

        let mut fut = std::pin::pin!(connect_to_tee_service(service));
        assert!(exec.run_until_stalled(&mut fut).is_pending());

        service_dir.add_entry("default", make_tee_service_entry()).expect("add_entry");
        let dev_connector = match exec.run_until_stalled(&mut fut) {
            Poll::Ready(res) => res.expect("connect_to_tee_service"),
            Poll::Pending => panic!("connect_to_tee_service stayed pending after instance arrived"),
        };

        assert_eq!(
            exec.run_until_stalled(&mut std::pin::pin!(async {
                assert_device_info_connects(&dev_connector).await;
                drop(dev_connector);
                scope.shutdown();
                scope.wait().await;
            })),
            Poll::Ready(()),
        );
    }

    #[fuchsia::test]
    fn connect_to_tee_service_empty_times_out() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let scope = vfs::execution_scope::ExecutionScope::new();
        let service_dir = vfs::pseudo_directory! {};
        let dir_proxy = vfs::directory::serve_read_only(service_dir, scope.clone());
        let service = Service::from_service_dir_proxy(dir_proxy, ServiceMarker);

        let mut fut = std::pin::pin!(connect_to_tee_service(service));
        assert!(exec.run_until_stalled(&mut fut).is_pending());

        exec.set_fake_time(fasync::MonotonicInstant::after(TEE_DEVICE_WAIT_TIMEOUT));
        let err = match exec.run_until_stalled(&mut fut) {
            Poll::Ready(res) => res.expect_err("expected timeout"),
            Poll::Pending => panic!("connect_to_tee_service did not time out"),
        };
        assert!(err.to_string().contains("No TEE devices found"), "unexpected error: {err}");

        assert_eq!(
            exec.run_until_stalled(&mut std::pin::pin!(async {
                scope.shutdown();
                scope.wait().await;
            })),
            Poll::Ready(()),
        );
    }
}
