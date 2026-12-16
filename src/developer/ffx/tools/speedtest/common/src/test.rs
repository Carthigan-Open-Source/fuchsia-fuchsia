// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::num::NonZeroU32;
use std::time::Duration;

use flex_fuchsia_developer_ffx_speedtest as fspeedtest;
use fuchsia_async as fasync;
use futures::TryStreamExt as _;
use test_case::test_case;

use crate::client::{self, PingReport, SocketTransferParams, SocketTransferReport};
use crate::server;

async fn with_client(f: impl AsyncFnOnce(client::Client)) {
    #[cfg(feature = "fdomain")]
    let client = fdomain_local::local_client_empty();
    #[cfg(not(feature = "fdomain"))]
    let client = fidl::endpoints::ZirconClient;
    let (client, mut server_rs) = client.create_proxy_and_stream::<fspeedtest::SpeedtestMarker>();
    let scope = fasync::Scope::new();
    let handle = scope.to_handle();
    let server = server::Server::new(scope);
    let _ = handle.spawn(async move {
        while let Some(req) = server_rs.try_next().await.expect("serve error") {
            server.handle_request(req).expect("handle request error");
        }
    });
    let client = client::Client::new(client).await.expect("client creation error");
    f(client).await;
    handle.on_no_tasks().await;
}

#[fuchsia::test]
async fn ping() {
    with_client(async |client| {
        let PingReport { max, avg, min } =
            client.ping(NonZeroU32::new(3).unwrap()).await.expect("ping failed");
        // We can't fake time in host tests so just ensure we're seeing nonzero
        // here.
        assert!(min > Duration::ZERO);
        assert!(avg >= min);
        assert!(max >= avg);
    })
    .await;
}

#[test_case(client::Direction::Tx, 10_000, fspeedtest::DEFAULT_BUFFER_SIZE, false, 1, false; "tx")]
#[test_case(client::Direction::Rx, 10_000, fspeedtest::DEFAULT_BUFFER_SIZE, false, 1, false; "rx")]
#[test_case(client::Direction::Rx, 10_000, 1_000, false, 1, true; "rx_multi_chunk")]
#[cfg_attr(feature = "fdomain", test_case(client::Direction::Tx, 10_000, fspeedtest::DEFAULT_BUFFER_SIZE, false, 5, false; "tx_multi"))]
#[cfg_attr(feature = "fdomain", test_case(client::Direction::Rx, 10_000, fspeedtest::DEFAULT_BUFFER_SIZE, true, 1, false; "rx_streaming"))]
#[cfg_attr(feature = "fdomain", test_case(client::Direction::Rx, 1_000_000, 64_000, true, 1, true; "rx_streaming_multi_chunk"))]
#[fuchsia::test]
async fn socket(
    direction: client::Direction,
    data_len: u32,
    buffer_len: u32,
    #[cfg_attr(not(feature = "fdomain"), expect(unused))] streaming_read: bool,
    #[cfg_attr(not(feature = "fdomain"), expect(unused))] writes_in_flight: u32,
    expect_first_chunk: bool,
) {
    with_client(async |client| {
        let data_len = NonZeroU32::new(data_len).unwrap();
        let buffer_len = NonZeroU32::new(buffer_len).unwrap();
        let SocketTransferReport { direction: got_direction, client, server } = client
            .socket(SocketTransferParams {
                direction,
                params: client::TransferParams {
                    data_len,
                    buffer_len,
                    #[cfg(feature = "fdomain")]
                    fdomain_params: client::FDomainTransferParams {
                        streaming_read,
                        writes_in_flight: NonZeroU32::new(writes_in_flight).unwrap(),
                    },
                },
            })
            .await
            .expect("test failed");

        assert_eq!(got_direction, direction);
        assert_eq!(server.transfer_len, data_len);
        assert_eq!(server.first_chunk, None);
        match direction {
            client::Direction::Tx => {
                assert_eq!(client.transfer_len, data_len);
                assert_eq!(client.first_chunk, None);
            }
            client::Direction::Rx => {
                if expect_first_chunk {
                    assert!(client.first_chunk.is_some());
                }
                let total =
                    client.transfer_len.get() + client.first_chunk.map_or(0, |fc| fc.bytes.get());
                assert_eq!(total, data_len.get());
            }
        }
        // We can't fake time in host tests so just ensure we're seeing nonzero
        // here.
        assert_ne!(client.duration, Duration::ZERO);
        assert_ne!(server.duration, Duration::ZERO);
    })
    .await;
}
