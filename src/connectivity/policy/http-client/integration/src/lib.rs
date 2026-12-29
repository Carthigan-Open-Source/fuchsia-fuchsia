// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![cfg(test)]

use assert_matches::assert_matches;
use component_events::events::*;
use component_events::matcher::*;
use fidl_fuchsia_net_http as http;
use fidl_fuchsia_net_resources as fnet_resources;
use fuchsia_async as fasync;
use fuchsia_component_test::ScopedInstance;
use futures::stream::FuturesUnordered;
use futures::{AsyncReadExt as _, FutureExt as _, StreamExt as _, select};
use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use test_case::test_case;

mod pkg;

const HTTP_CLIENT_URL: &str = "http-client#meta/http-client.cm";
const ROOT_DOCUMENT: &str = "Root document\n";

fn big_vec() -> Vec<u8> {
    (0..(32usize << 20)).map(|n| n as u8).collect()
}

const TRIGGER_301: &str = "/trigger_301";
const SEE_OTHER: &str = "/see_other";
const LOOP1: &str = "/loop1";
const LOOP2: &str = "/loop2";
const PENDING: &str = "/pending";
const BIG_STREAM: &str = "/big_stream";

async fn run_without_connecting<F: Future<Output = ()>>(
    behavior: &str,
    func: impl FnOnce(SocketAddr, ScopedInstance) -> F,
) {
    use futures::future::Either;
    use hyper::{Method, Response, StatusCode, header};

    let addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0);
    let listener = fasync::net::TcpListener::bind(&addr).expect("bind");
    let server_addr = listener.local_addr().expect("local address");

    const ROOT: &str = "/";
    let root = || ROOT.try_into().expect("root location");
    let loop1 = || LOOP1.try_into().expect("loop1 location");
    let loop2 = || LOOP2.try_into().expect("loop2 location");

    let svc = Arc::new(move |req: hyper::Request<hyper::body::Incoming>| {
        let ready = |t: Response<http_body_util::Full<hyper::body::Bytes>>| {
            std::future::ready(t).left_future()
        };
        let pending = std::future::pending().right_future();

        match (req.method(), req.uri().path()) {
            (&Method::GET, ROOT) => {
                let response = Response::new(http_body_util::Full::new(ROOT_DOCUMENT.into()));
                ready(response)
            }
            (&Method::GET, TRIGGER_301) => {
                let mut response = Response::new(http_body_util::Full::default());
                *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
                assert_eq!(response.headers_mut().insert(header::LOCATION, root()), None);
                ready(response)
            }
            (&Method::POST, SEE_OTHER) => {
                let mut response = Response::new(http_body_util::Full::default());
                *response.status_mut() = StatusCode::SEE_OTHER;
                assert_eq!(response.headers_mut().insert(header::LOCATION, root()), None);
                ready(response)
            }
            (&Method::GET, LOOP1) => {
                let mut response = Response::new(http_body_util::Full::default());
                *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
                assert_eq!(response.headers_mut().insert(header::LOCATION, loop2()), None);
                ready(response)
            }
            (&Method::GET, LOOP2) => {
                let mut response = Response::new(http_body_util::Full::default());
                *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
                assert_eq!(response.headers_mut().insert(header::LOCATION, loop1()), None);
                ready(response)
            }
            (&Method::GET, PENDING) => pending,
            (&Method::GET, BIG_STREAM) => {
                let encoding = "application/octet-stream".try_into().expect("octet stream");
                let mut response = Response::new(http_body_util::Full::new(big_vec().into()));
                assert_eq!(
                    response.headers_mut().insert(header::TRANSFER_ENCODING, encoding),
                    None
                );
                ready(response)
            }
            _ => {
                let mut response = Response::new(http_body_util::Full::default());
                *response.status_mut() = StatusCode::NOT_FOUND;
                ready(response)
            }
        }
        .map(Ok::<_, Infallible>)
    });

    let server = fasync::Task::spawn(async move {
        let mut listener = listener;
        loop {
            match listener.accept().await {
                Ok((next_listener, conn, _)) => {
                    listener = next_listener;
                    let io =
                        hyper_util::rt::TokioIo::new(fuchsia_hyper::TcpStream { stream: conn });
                    let svc = svc.clone();
                    let service = hyper::service::service_fn(move |req| (*svc)(req));
                    fasync::Task::spawn(async move {
                        let _ =
                            hyper_util::server::conn::auto::Builder::new(fuchsia_hyper::Executor)
                                .serve_connection(io, service)
                                .await;
                    })
                    .detach();
                }
                Err(_) => break,
            }
        }
    });

    let http_client = ScopedInstance::new(behavior.into(), HTTP_CLIENT_URL.into())
        .await
        .expect("failed to create http-client");
    let fut = pin!(func(server_addr, http_client));
    match futures::future::select(fut, server).await {
        Either::Left(((), _server)) => {}
        Either::Right((result, _fut)) => {
            panic!("hyper server exited: {:?}", result);
        }
    }
}

async fn run<F: Future<Output = ()>>(
    behavior: &str,
    func: impl FnOnce(http::LoaderProxy, SocketAddr) -> F,
) {
    run_without_connecting(behavior, move |addr, http_client| async move {
        let loader = http_client
            .connect_to_protocol_at_exposed_dir()
            .expect("failed to connect to http client");
        func(loader, addr).await;
    })
    .await
}

fn make_request(
    method: &str,
    url: String,
    deadline: Option<zx::MonotonicInstant>,
) -> http::Request {
    // Unless specified by the caller, use an infinite timeout to avoid flakes.
    let deadline = deadline.unwrap_or(zx::MonotonicInstant::INFINITE);
    http::Request {
        url: Some(url),
        method: Some(method.to_string()),
        headers: None,
        body: None,
        deadline: Some(deadline.into_nanos()),
        ..Default::default()
    }
}

fn check_response_common(response: &http::Response, expected_header_names: &[&str]) {
    let http::Response { error, status_code, headers, .. } = response;
    assert_eq!(error, &None);
    assert_eq!(status_code, &Some(200));
    // If the webserver started above ever returns different headers, or changes the order, this
    // assertion will fail. Note that case doesn't matter, and can vary across HTTP client
    // implementations, so we lowercase all the header keys before checking.
    let response_header_names = headers
        .as_ref()
        .map(|headers| {
            headers
                .iter()
                .map(|http::Header { name, value: _ }| {
                    std::str::from_utf8(name).map(str::to_lowercase)
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose();
    let response_header_names = response_header_names.as_ref().map(|option| {
        option.as_ref().map(|vec| vec.iter().map(std::string::String::as_str).collect::<Vec<_>>())
    });
    let response_header_names =
        response_header_names.as_ref().map(|option| option.as_ref().map(|vec| vec.as_slice()));
    assert_eq!(response_header_names, Ok(Some(expected_header_names)));
}

fn check_response(response: &http::Response) {
    check_response_common(response, &["content-length", "date"]);
}

fn check_response_big(response: &http::Response) {
    check_response_common(response, &["transfer-encoding", "date"]);
}

async fn check_body(body: Option<zx::Socket>, mut expected: &[u8]) {
    let body = body.expect("response did not include body socket");
    let mut body = fasync::Socket::from_socket(body);

    let mut buf = [0; 1024];
    while !expected.is_empty() {
        let n = body.read(&mut buf).await.expect("failed to read from response body socket");
        assert_eq!(buf[..n], expected[..n]);
        expected = &expected[n..];
    }
    assert_eq!(body.read(&mut buf).await.expect("failed to read EOF from response body socket"), 0);
}

fn start_loader_http(
    loader: &http::LoaderProxy,
    addr: SocketAddr,
) -> impl Future<Output = ()> + use<> {
    // `LoaderProxy::fetch` serializes and writes the request into the channel synchronously,
    // allowing callers to pipeline the first request before handing `server_end` to `Connect`.
    let fetch_fut = loader.fetch(make_request("GET", format!("http://{addr}"), None));
    async move {
        let response = fetch_fut.await.expect("failed to fetch");
        let () = check_response(&response);
        let http::Response { body, .. } = response;
        let () = check_body(body, ROOT_DOCUMENT.as_bytes()).await;
    }
}

async fn check_loader_http(loader: http::LoaderProxy, addr: SocketAddr) {
    start_loader_http(&loader, addr).await;
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_fetch_http(behavior: &str) {
    run(behavior, check_loader_http).await
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_loader_connector_fetch_http(behavior: &str) {
    let (addr, accept_count, _server) = start_counting_http_server();
    let mut event_stream = EventStream::open().await.expect("open event stream");
    let http_client = ScopedInstance::new(behavior.into(), HTTP_CLIENT_URL.into())
        .await
        .expect("create http-client");
    let connector: http::LoaderConnectorProxy = http_client
        .connect_to_protocol_at_exposed_dir()
        .expect("failed to connect to LoaderConnector");
    let (loader, loader_server_end) = fidl::endpoints::create_proxy::<http::LoaderMarker>();
    let first_fetch = start_loader_http(&loader, addr);
    connector
        .connect(http::LoaderOptions::default(), loader_server_end)
        .expect("failed to call LoaderConnector.Connect");
    first_fetch.await;
    if behavior == "idle_1ms" {
        expect_started(&mut event_stream, &http_client.moniker()).await;
        expect_stopped(&mut event_stream, &http_client.moniker()).await;

        // Send `Start` on the escrowed `loader` and hold `keepalive_rx` before acknowledging
        // `OnResponse`. That revives `loader` via `Loader-connected` and keeps an active
        // `LoaderControlHandle` on `loader`'s stream so neither `http-client` nor `loader`'s 1ms
        // stall timer can unbind and drop `session_client` between sequential `Fetch` calls.
        let (keepalive_tx, keepalive_rx) =
            fidl::endpoints::create_endpoints::<http::LoaderClientMarker>();
        loader
            .start(make_request("GET", format!("http://{addr}"), None), keepalive_tx)
            .expect("call Start on escrowed Loader");
        expect_started(&mut event_stream, &http_client.moniker()).await;
        let _: zx::Signals = fasync::OnSignals::new(&keepalive_rx, zx::Signals::CHANNEL_READABLE)
            .await
            .expect("wait for OnResponse on revived Loader");

        // The revived `Loader` must preserve per-channel TCP connection pooling rather than
        // falling back to unpooled legacy mode, and the escrowed `LoaderConnector` must also
        // remain usable.
        assert_loader_reuses_connection(&loader, addr, &accept_count).await;

        let (revived_loader, revived_loader_server) =
            fidl::endpoints::create_proxy::<http::LoaderMarker>();
        connector
            .connect(http::LoaderOptions::default(), revived_loader_server)
            .expect("call Connect on revived LoaderConnector");
        check_loader_http(revived_loader, addr).await;

        drop(keepalive_rx);
    }
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_fetch_past_deadline(behavior: &str) {
    run(behavior, |loader, addr| async move {
        // Deadline expired 10 minutes ago!
        let deadline = Some(zx::MonotonicInstant::after(zx::MonotonicDuration::from_minutes(-10)));
        let http::Response { error, body, .. } = loader
            .fetch(make_request("GET", format!("http://{}", addr), deadline))
            .await
            .expect("failed to fetch");

        assert_eq!(error, Some(http::Error::DeadlineExceeded));
        assert_eq!(body, None);
    })
    .await
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_fetch_response_too_slow(behavior: &str) {
    run(behavior, |loader, addr| async move {
        // Deadline expires 100ms from now.
        let deadline = Some(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(100)));
        let http::Response { error, body, .. } = loader
            .fetch(make_request("GET", format!("http://{}{}", addr, PENDING), deadline))
            .await
            .expect("failed to fetch");

        assert_eq!(error, Some(http::Error::DeadlineExceeded));
        assert_eq!(body, None);
    })
    .await
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_fetch_https(behavior: &str) {
    run(behavior, |loader, addr| async move {
        let http::Response { error, body, .. } = loader
            .fetch(make_request("GET", format!("https://{}", addr), None))
            .await
            .expect("failed to fetch");

        assert_eq!(error, Some(http::Error::Connect));
        assert_eq!(body, None);
    })
    .await
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_start_http(behavior: &str) {
    run(behavior, |loader, addr| async move {
        let (tx, rx) = fidl::endpoints::create_endpoints();

        let () = loader
            .start(make_request("GET", format!("http://{}", addr), None), tx)
            .expect("failed to start");

        let mut rx = rx.into_stream();

        let (response, responder) = rx
            .next()
            .await
            .expect("stream error")
            .expect("request error")
            .into_on_response()
            .expect("failed to convert to event stream");

        let () = check_response(&response);
        let http::Response { body, .. } = response;
        let () = check_body(body, ROOT_DOCUMENT.as_bytes()).await;

        let () = responder.send().expect("failed to respond");
        check_loader_http(loader, addr).await;
    })
    .await
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_fetch_redirect(behavior: &str) {
    run(behavior, |loader, addr| async move {
        let response = loader
            .fetch(make_request("GET", format!("http://{}{}", addr, TRIGGER_301), None))
            .await
            .expect("failed to fetch");
        let () = check_response(&response);
        let http::Response { body, final_url, .. } = response;
        let () = check_body(body, ROOT_DOCUMENT.as_bytes()).await;
        assert_eq!(final_url, Some(format!("http://{}/", addr)));
    })
    .await
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_start_redirect(behavior: &str) {
    run(behavior, |loader, addr| async move {
        let (tx, rx) = fidl::endpoints::create_endpoints();

        let () = loader
            .start(make_request("GET", format!("http://{}{}", addr, TRIGGER_301), None), tx)
            .expect("failed to start");

        let mut rx = rx.into_stream();

        let (http::Response { status_code, redirect, .. }, responder) = rx
            .next()
            .await
            .expect("stream error")
            .expect("request error")
            .into_on_response()
            .expect("failed to convert to event stream");

        assert_eq!(status_code, Some(301));
        assert_eq!(
            redirect,
            Some(http::RedirectTarget {
                method: Some("GET".to_string()),
                url: Some(format!("http://{}/", addr)),
                referrer: None,
                ..Default::default()
            })
        );

        let () = responder.send().expect("failed to respond");

        let (response, responder) = rx
            .next()
            .await
            .expect("stream error")
            .expect("request error")
            .into_on_response()
            .expect("failed to convert to event stream");
        let () = check_response(&response);
        let http::Response { body, final_url, .. } = response;
        let () = check_body(body, ROOT_DOCUMENT.as_bytes()).await;
        assert_eq!(final_url, Some(format!("http://{}/", addr)));

        let () = responder.send().expect("failed to respond");
    })
    .await
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_fetch_see_other(behavior: &str) {
    run(behavior, |loader, addr| async move {
        let response = loader
            .fetch(make_request("POST", format!("http://{}{}", addr, SEE_OTHER), None))
            .await
            .expect("failed to fetch");
        let () = check_response(&response);
        let http::Response { body, final_url, .. } = response;
        let () = check_body(body, ROOT_DOCUMENT.as_bytes()).await;
        assert_eq!(final_url, Some(format!("http://{}/", addr)));
    })
    .await
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_start_see_other(behavior: &str) {
    run(behavior, |loader, addr| async move {
        let (tx, rx) = fidl::endpoints::create_endpoints();

        let () = loader
            .start(make_request("POST", format!("http://{}{}", addr, SEE_OTHER), None), tx)
            .expect("failed to start");

        let mut rx = rx.into_stream();

        let (http::Response { status_code, redirect, .. }, responder) = rx
            .next()
            .await
            .expect("stream error")
            .expect("request error")
            .into_on_response()
            .expect("failed to convert to event stream");

        assert_eq!(status_code, Some(303));
        assert_eq!(
            redirect,
            Some(http::RedirectTarget {
                method: Some("GET".to_string()),
                url: Some(format!("http://{}/", addr)),
                referrer: None,
                ..Default::default()
            })
        );

        let () = responder.send().expect("failed to respond");

        let (response, responder) = rx
            .next()
            .await
            .expect("stream error")
            .expect("request error")
            .into_on_response()
            .expect("failed to convert to event stream");

        let () = check_response(&response);
        let http::Response { body, final_url, .. } = response;
        let () = check_body(body, ROOT_DOCUMENT.as_bytes()).await;
        assert_eq!(final_url, Some(format!("http://{}/", addr)));

        let () = responder.send().expect("failed to respond");
    })
    .await
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_fetch_max_redirect(behavior: &str) {
    run(behavior, |loader, addr| async move {
        let http::Response { status_code, redirect, .. } = loader
            .fetch(make_request("GET", format!("http://{}{}", addr, LOOP1), None))
            .await
            .expect("failed to fetch");
        // The last request in the redirect loop will always return status code 301
        assert_eq!(status_code, Some(301));
        assert_eq!(
            redirect,
            Some(http::RedirectTarget {
                method: Some("GET".to_string()),
                url: Some(format!("http://{}{}", addr, LOOP2)),
                referrer: None,
                ..Default::default()
            })
        );
    })
    .await
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_start_redirect_loop(behavior: &str) {
    run(behavior, |loader, addr| async move {
        let (tx, rx) = fidl::endpoints::create_endpoints();

        let () = loader
            .start(make_request("GET", format!("http://{}{}", addr, LOOP1), None), tx)
            .expect("failed to start");

        let mut rx = rx.into_stream();

        for () in std::iter::repeat(()).take(3) {
            let (http::Response { status_code, redirect, .. }, responder) = rx
                .next()
                .await
                .expect("stream error")
                .expect("request error")
                .into_on_response()
                .expect("failed to convert to event stream");

            assert_eq!(status_code, Some(301));
            assert_eq!(
                redirect,
                Some(http::RedirectTarget {
                    method: Some("GET".to_string()),
                    url: Some(format!("http://{}{}", addr, LOOP2)),
                    referrer: None,
                    ..Default::default()
                })
            );

            let () = responder.send().expect("failed to respond");

            let (http::Response { status_code, redirect, .. }, responder) = rx
                .next()
                .await
                .expect("stream error")
                .expect("request error")
                .into_on_response()
                .expect("failed to convert to event stream");

            assert_eq!(status_code, Some(301));
            assert_eq!(
                redirect,
                Some(http::RedirectTarget {
                    method: Some("GET".to_string()),
                    url: Some(format!("http://{}{}", addr, LOOP1)),
                    referrer: None,
                    ..Default::default()
                })
            );

            let () = responder.send().expect("failed to respond");
        }
    })
    .await
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_fetch_http_big_stream(behavior: &str) {
    run(behavior, |loader, addr| async move {
        let response = loader
            .fetch(make_request("GET", format!("http://{}{}", addr, BIG_STREAM), None))
            .await
            .expect("failed to fetch");

        let () = check_response_big(&response);
        let http::Response { body, .. } = response;
        let () = check_body(body, &big_vec()).await;
    })
    .await
}

/// Tests that the `http-client` component can actually stop if we configure it so.
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_http_client_stops(behavior: &str) {
    run_without_connecting(behavior, |addr, http_client| async move {
        let mut event_stream = EventStream::open().await.unwrap();

        // Connect to the loader.
        let loader: http::LoaderProxy = http_client.connect_to_protocol_at_exposed_dir().unwrap();

        // Cause the framework to deliver the loader server endpoint to the component.
        // This will start the component.
        check_loader_http(loader.clone(), addr).await;
        _ = EventMatcher::ok()
            .moniker(http_client.moniker())
            .wait::<Started>(&mut event_stream)
            .await
            .unwrap();

        // Wait for the component to stop because the connection stalled.
        _ = EventMatcher::ok()
            .stop(Some(ExitStatusMatcher::Clean))
            .moniker(http_client.moniker())
            .wait::<Stopped>(&mut event_stream)
            .await
            .unwrap();

        // Now make a two-way call on the connection again and it should still work
        // (by starting the component again).
        check_loader_http(loader.clone(), addr).await;
        _ = EventMatcher::ok()
            .moniker(http_client.moniker())
            .wait::<Started>(&mut event_stream)
            .await
            .unwrap();
    })
    .await
}

pub(crate) async fn expect_started(event_stream: &mut EventStream, moniker: &str) {
    let _: Started = EventMatcher::ok()
        .moniker(moniker)
        .wait::<Started>(event_stream)
        .await
        .expect("wait for Started event");
}

pub(crate) async fn expect_stopped(event_stream: &mut EventStream, moniker: &str) {
    let _: Stopped = EventMatcher::ok()
        .stop(Some(ExitStatusMatcher::Clean))
        .moniker(moniker)
        .wait::<Stopped>(event_stream)
        .await
        .expect("wait for clean Stopped event");
}

fn counting_http_response() -> hyper::Response<http_body_util::Full<hyper::body::Bytes>> {
    hyper::Response::new(http_body_util::Full::new(hyper::body::Bytes::from_static(
        ROOT_DOCUMENT.as_bytes(),
    )))
}

pub(crate) fn start_counting_http_server() -> (SocketAddr, Arc<AtomicUsize>, fasync::Scope) {
    let addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0);
    let listener = fasync::net::TcpListener::bind(&addr).expect("bind");
    let server_addr = listener.local_addr().expect("local address");
    let accept_count = Arc::new(AtomicUsize::new(0));
    let accept_count_server = Arc::clone(&accept_count);

    let scope = fasync::Scope::new();
    let conn_scope = scope.to_handle();
    let _: fasync::JoinHandle<()> = scope.spawn(async move {
        let mut listener = listener;
        loop {
            let (next_listener, conn, _) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    log::info!("counting HTTP server accept failed: {e:?}");
                    break;
                }
            };
            listener = next_listener;
            let _: usize = accept_count_server.fetch_add(1, Ordering::SeqCst);
            let io = hyper_util::rt::TokioIo::new(fuchsia_hyper::TcpStream { stream: conn });
            let service =
                hyper::service::service_fn(|_req: hyper::Request<hyper::body::Incoming>| async {
                    Ok::<_, Infallible>(counting_http_response())
                });
            let _: fasync::JoinHandle<()> = conn_scope.spawn(async move {
                if let Err(e) =
                    hyper_util::server::conn::auto::Builder::new(fuchsia_hyper::Executor)
                        .serve_connection(io, service)
                        .await
                {
                    log::info!("counting HTTP server connection failed: {e:?}");
                }
            });
        }
    });

    (server_addr, accept_count, scope)
}

/// Issues sequential fetches on `loader` until one completes without increasing `accept_count`,
/// proving the channel reuses keep-alive TCP connections without racing `hyper-util`'s
/// asynchronous `on_idle` pool return.
async fn assert_loader_reuses_connection(
    loader: &http::LoaderProxy,
    addr: SocketAddr,
    accept_count: &AtomicUsize,
) {
    const MAX_ATTEMPTS: usize = 10;
    for _ in 0..MAX_ATTEMPTS {
        let before = accept_count.load(Ordering::SeqCst);
        check_loader_http(loader.clone(), addr).await;
        let after = accept_count.load(Ordering::SeqCst);
        if after == before {
            return;
        }
    }
    panic!("expected Loader to reuse a pooled TCP connection within {MAX_ATTEMPTS} fetches");
}

#[fuchsia::test]
async fn test_loader_connector_connection_reuse() {
    let (addr, accept_count, _server) = start_counting_http_server();
    let http_client = ScopedInstance::new("never_idle".into(), HTTP_CLIENT_URL.into())
        .await
        .expect("create http-client");
    let connector: http::LoaderConnectorProxy =
        http_client.connect_to_protocol_at_exposed_dir().expect("connect LoaderConnector");

    let (loader_a, loader_a_server) = fidl::endpoints::create_proxy::<http::LoaderMarker>();
    connector.connect(http::LoaderOptions::default(), loader_a_server).expect("connect loader_a");
    let (loader_b, loader_b_server) = fidl::endpoints::create_proxy::<http::LoaderMarker>();
    connector.connect(http::LoaderOptions::default(), loader_b_server).expect("connect loader_b");

    // Interleave requests while both Loaders remain open to verify per-channel pooling and
    // isolation between concurrent channels.
    assert_loader_reuses_connection(&loader_a, addr, &accept_count).await;
    let accepts_after_a = accept_count.load(Ordering::SeqCst);
    check_loader_http(loader_b.clone(), addr).await;
    assert_eq!(accept_count.load(Ordering::SeqCst), accepts_after_a + 1);
    assert_loader_reuses_connection(&loader_b, addr, &accept_count).await;

    // Completing a `Start` request must leave the connected `Loader` open and preserve its pool.
    let (start_tx, start_rx) = fidl::endpoints::create_endpoints::<http::LoaderClientMarker>();
    loader_a
        .start(make_request("GET", format!("http://{addr}"), None), start_tx)
        .expect("call Start on loader_a");
    let (start_resp, start_responder) = start_rx
        .into_stream()
        .next()
        .await
        .expect("expected OnResponse")
        .expect("LoaderClient error")
        .into_on_response()
        .expect("expected OnResponse variant");
    check_response(&start_resp);
    check_body(start_resp.body, ROOT_DOCUMENT.as_bytes()).await;
    start_responder.send().expect("ack OnResponse");
    assert_loader_reuses_connection(&loader_a, addr, &accept_count).await;
}

/// Dropping `LoaderConnector` while a vended `Loader` has an in-flight `Start` call must keep
/// `http-client` alive until the `LoaderClient` closes.
#[fuchsia::test]
async fn test_loader_connector_start_blocks_stop_after_connector_dropped() {
    let (addr, _accept_count, _server) = start_counting_http_server();
    let mut event_stream = EventStream::open().await.expect("open event stream");
    let http_client = ScopedInstance::new("idle_1ms".into(), HTTP_CLIENT_URL.into())
        .await
        .expect("create http-client");
    let connector: http::LoaderConnectorProxy =
        http_client.connect_to_protocol_at_exposed_dir().expect("connect LoaderConnector");

    let (loader, loader_server) = fidl::endpoints::create_proxy::<http::LoaderMarker>();
    connector.connect(http::LoaderOptions::default(), loader_server).expect("connect loader");
    drop(connector);

    let (client_tx, client_rx) = fidl::endpoints::create_endpoints::<http::LoaderClientMarker>();
    loader
        .start(make_request("GET", format!("http://{addr}"), None), client_tx)
        .expect("call Start on vended Loader");

    expect_started(&mut event_stream, &http_client.moniker()).await;
    let _: zx::Signals = fasync::OnSignals::new(&client_rx, zx::Signals::CHANNEL_READABLE)
        .await
        .expect("wait for OnResponse");

    let mut stop_event = Box::pin(
        EventMatcher::ok()
            .stop(Some(ExitStatusMatcher::Clean))
            .moniker(http_client.moniker())
            .wait::<Stopped>(&mut event_stream)
            .fuse(),
    );
    select! {
        event = &mut stop_event => panic!("Unexpected stop event while LoaderClient open: {event:?}"),
        _ = fasync::Timer::new(fasync::MonotonicDuration::from_millis(200)).fuse() => {},
    };

    drop(client_rx);
    drop(loader);
    let _: Stopped = stop_event.await.expect("wait for clean stop after LoaderClient closed");
}

#[fuchsia::test]
async fn test_loader_connector_epitaphs() {
    let http_client = ScopedInstance::new("never_idle".into(), HTTP_CLIENT_URL.into())
        .await
        .expect("create http-client");
    let connector: http::LoaderConnectorProxy =
        http_client.connect_to_protocol_at_exposed_dir().expect("connect LoaderConnector");

    // Passing `network_token` before `SocketProviderConnector` binding is wired up closes
    // the vended `Loader` with `ZX_ERR_NOT_SUPPORTED`.
    let (token, _peer) = zx::EventPair::create();
    let (loader, loader_server) = fidl::endpoints::create_proxy::<http::LoaderMarker>();
    connector
        .connect(
            http::LoaderOptions {
                network_token: Some(fnet_resources::NetworkToken { value: token }),
                ..Default::default()
            },
            loader_server,
        )
        .expect("call LoaderConnector.Connect");
    assert_matches!(
        loader.take_event_stream().next().await,
        Some(Err(fidl::Error::ClientChannelClosed { epitaph, .. }))
            if epitaph == zx::Status::NOT_SUPPORTED
    );
}

/// Tests that the `http-client` component doesn't stop if we configure it so.
#[test_case("never_idle")]
#[fuchsia::test]
async fn test_http_client_never_stops(behavior: &str) {
    run_without_connecting(behavior, |addr, http_client| async move {
        let mut event_stream = EventStream::open().await.unwrap();

        // Connect to the loader.
        let loader: http::LoaderProxy = http_client.connect_to_protocol_at_exposed_dir().unwrap();

        // Cause the framework to deliver the loader server endpoint to the component.
        // This will start the component.
        check_loader_http(loader.clone(), addr).await;
        _ = EventMatcher::ok()
            .moniker(http_client.moniker())
            .wait::<Started>(&mut event_stream)
            .await
            .unwrap();

        // Wait a while. `http-client` should not stop.
        // A timeout is not the most ideal thing. But if `http-client` incorrectly stopped,
        // this test will flake. Having a flakily failing test should better than no test.
        let mut stop_event = Box::pin(
            EventMatcher::ok()
                .moniker(http_client.moniker())
                .wait::<Stopped>(&mut event_stream)
                .fuse(),
        );
        select! {
            event = &mut stop_event => panic!("Unexpected stop event {event:?}"),
            _ = fasync::Timer::new(fasync::MonotonicDuration::from_millis(200)).fuse() => {},
        };
    })
    .await
}

/// If the client makes a `Start` FIDL call, the `LoaderClient` connection should prevent the
/// component from exiting, even if there were no requests on that connection. The reason is
/// the derived `LoaderClient` connection has state/context associated with it, and we
/// configure the `http-client.cm` to not stop if those connections are open.
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_fetch_http_long_start_call_blocks_stop(behavior: &str) {
    run_without_connecting(behavior, |addr, http_client| async move {
        let mut event_stream = EventStream::open().await.unwrap();

        // Connect to the loader with a buffered `Start` call.
        let (client_end, server_end) = fidl::endpoints::create_endpoints::<http::LoaderMarker>();
        let loader = client_end.into_proxy();
        let (tx, rx) = fidl::endpoints::create_endpoints();
        let () = loader
            .start(make_request("GET", format!("http://{}{}", addr, LOOP1), None), tx)
            .expect("failed to start");
        http_client.connect_request_to_protocol_at_exposed_dir(server_end).unwrap();

        _ = EventMatcher::ok()
            .moniker(http_client.moniker())
            .wait::<Started>(&mut event_stream)
            .await
            .unwrap();
        _ = fasync::OnSignals::new(&rx, zx::Signals::CHANNEL_READABLE).await.unwrap();

        // Wait beyond the 1ms timeout. `http-client` should not stop.
        // A timeout is not the most ideal thing. But if `http-client` incorrectly stopped,
        // this test will flake. Having a flakily failing test should better than no test.
        let mut stop_event = Box::pin(
            EventMatcher::ok()
                .moniker(http_client.moniker())
                .wait::<Stopped>(&mut event_stream)
                .fuse(),
        );
        select! {
            event = &mut stop_event => panic!("Unexpected stop event {event:?}"),
            _ = fasync::Timer::new(fasync::MonotonicDuration::from_millis(200)).fuse() => {},
        };

        // `http-client` should still respond to connection requests. This would hang if the
        // component incorrectly prematurely escrowed the outgoing directory.
        check_loader_http(http_client.connect_to_protocol_at_exposed_dir().unwrap(), addr).await;

        // Close the `LoaderClient`. `http-client` should then stop.
        drop(rx);
        _ = stop_event.await;
    })
    .await
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_fetch_http_many_requests_at_different_intervals(behavior: &str) {
    run(behavior, |loader, addr| async move {
        // The http-client component may be configured to stop when idling for 1ms in the test,
        // so we exercise request delays around that range.
        for delay in 990..1010 {
            check_loader_http(loader.clone(), addr).await;
            fasync::Timer::new(fasync::MonotonicDuration::from_micros(delay)).await;
        }
    })
    .await
}

#[test_case("never_idle")]
#[test_case("idle_1ms")]
#[fuchsia::test]
async fn test_fetch_http_many_concurrent_connections_at_different_intervals(behavior: &str) {
    run_without_connecting(behavior, |addr, http_client| async move {
        // The http-client component may be configured to stop when idling for 1ms in the test,
        // so we exercise request delays around that range.
        for delay in 990..1010 {
            let tasks = FuturesUnordered::new();

            for _ in 0..5 {
                let loader: http::LoaderProxy =
                    http_client.connect_to_protocol_at_exposed_dir().unwrap();
                tasks.push(check_loader_http(loader, addr));
            }

            let () = tasks.collect().await;
            fasync::Timer::new(fasync::MonotonicDuration::from_micros(delay)).await;
        }
    })
    .await
}

#[fuchsia::test]
async fn test_legacy_loader_does_not_pool_across_requests() {
    let (addr, accept_count, _server) = start_counting_http_server();
    let http_client = ScopedInstance::new("never_idle".into(), HTTP_CLIENT_URL.into())
        .await
        .expect("create http-client");
    let loader: http::LoaderProxy =
        http_client.connect_to_protocol_at_exposed_dir().expect("connect Loader");

    // Legacy `fuchsia.net.http/Loader` opens a fresh `HttpsClient` per request rather than
    // pooling keep-alive connections across requests on the channel.
    check_loader_http(loader.clone(), addr).await;
    check_loader_http(loader, addr).await;
    assert_eq!(accept_count.load(Ordering::SeqCst), 2);
}
