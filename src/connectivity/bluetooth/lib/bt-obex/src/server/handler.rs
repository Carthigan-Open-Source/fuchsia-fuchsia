// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use async_trait::async_trait;
use futures::future;
use futures::stream::{self, BoxStream, Stream, StreamExt};
use std::fmt;

use crate::header::{Header, HeaderSet};
use crate::operation::ResponseCode;

/// An operation can be rejected with a `ResponseCode` and optional headers describing the
/// reason for rejection.
pub type ObexOperationError = (ResponseCode, HeaderSet);

/// Helper function for creating an [ObexOperationError] with the specified [ResponseCode]
/// and a [Header::Description] with the reason.
pub fn new_operation_error(code: ResponseCode, reason: &str) -> ObexOperationError {
    (code, HeaderSet::from_header(Header::Description(reason.into())))
}

pub type ObexResult<T> = Result<T, ObexOperationError>;

/// Response returned by [`ObexServerHandler::get_data`] when accepting a GET request.
///
/// `headers` are the informational headers describing the payload. They are sent in the first
/// response packet, as required by MAP v1.4.2 Section 6.3.2 and BIP v1.2.1 Section 5.2.3, and must
/// not include `Body` or `EndOfBody`. `ObexServer` splits the payload into packets and adds those
/// headers.
pub struct GetResponse {
    pub(super) headers: HeaderSet,
    /// The chunks of the payload, or None if the response has no payload.
    pub(super) body: Option<BoxStream<'static, ObexResult<Vec<u8>>>>,
}

impl fmt::Debug for GetResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GetResponse")
            .field("headers", &self.headers)
            .field("has_body", &self.body.is_some())
            .finish_non_exhaustive()
    }
}

impl GetResponse {
    /// A response without a payload, e.g. for a PBAP or MAP request with `MaxListCount = 0`.
    pub fn headers_only(headers: HeaderSet) -> Self {
        Self { headers, body: None }
    }

    /// A response with a payload that is already in memory.
    pub fn data(headers: HeaderSet, data: Vec<u8>) -> Self {
        Self::stream(headers, stream::once(future::ready(Ok(data))))
    }

    /// A response with a payload that is read from `stream` as it is sent, so that a large payload
    /// doesn't need to be in memory.
    ///
    /// Each item is the next chunk of the payload, of any size. An `Err` ends the operation and is
    /// sent to the peer. The server drops `stream` when the operation ends.
    pub fn stream(
        headers: HeaderSet,
        stream: impl Stream<Item = ObexResult<Vec<u8>>> + Send + 'static,
    ) -> Self {
        Self { headers, body: Some(stream.boxed()) }
    }
}

/// An interface that implements the OBEX Server role.
/// This interface roughly corresponds to the operations defined in OBEX v1.5.
/// `ObexServer` only invokes non-`connect` methods after a `CONNECT` operation has been accepted.
#[async_trait]
pub trait ObexServerHandler {
    /// A request to initiate the CONNECT operation.
    /// `headers` are the informational headers provided by the remote OBEX client.
    ///
    /// Directed OBEX connections are automatically supported by the `ObexServer` and needn't be
    /// handled in this response. Specifically, the `ConnectionIdentifier` is automatically
    /// added and shouldn't be included here.
    ///
    /// Returns `Ok` with any response headers if the CONNECT request is accepted.
    /// Returns `Err` with a rejection code and headers if the CONNECT request is rejected.
    async fn connect(&mut self, headers: HeaderSet) -> ObexResult<HeaderSet>;

    /// A request to disconnect the OBEX connection.
    /// `headers` are the informational headers provided by the remote OBEX client.
    /// Returns informational headers in response to the request.
    async fn disconnect(&mut self, headers: HeaderSet) -> HeaderSet;

    /// A request to set the current working folder on the device.
    /// `headers` are the informational headers provided by the remote OBEX client.
    /// If `backup` is `true`, then the remote requests to backup one directory before setting the
    /// path.
    /// If `create` is `true`, then the remote requests to create the path if it does not exist.
    /// If `create` is `false` and the path doesn't exist, `Err` should be returned.
    /// Returns `Ok` with any response headers if the SET_PATH request is accepted.
    /// Returns `Err` with a rejection code and headers if the SET_PATH request is rejected.
    async fn set_path(
        &mut self,
        headers: HeaderSet,
        backup: bool,
        create: bool,
    ) -> ObexResult<HeaderSet>;

    /// A request to get information about a data payload from the local OBEX server.
    /// `headers` are the headers provided by the remote OBEX client that specify the desired
    /// information.
    /// Returns `Ok` with headers if accepted.
    /// Returns `Err` with a rejection code and optional headers if rejected.
    async fn get_info(&mut self, headers: HeaderSet) -> ObexResult<HeaderSet>;

    /// A request to get data from the local OBEX server.
    /// `headers` are the informational headers provided by the remote OBEX client that identify
    /// the payload to be retrieved.
    /// Returns `Ok` with a [`GetResponse`] if accepted.
    /// Returns `Err` with a rejection code and optional headers if rejected.
    async fn get_data(&mut self, headers: HeaderSet) -> ObexResult<GetResponse>;

    /// A request to put data in the local OBEX server.
    /// `data` is the payload to be written.
    /// `headers` are the informational headers provided by the remote OBEX client that describe
    /// the payload.
    /// Returns `Ok` with optional response headers if accepted.
    /// Returns `Err` with a rejection code and optional headers if rejected.
    async fn put(&mut self, data: Vec<u8>, headers: HeaderSet) -> ObexResult<HeaderSet>;

    /// A request to delete data in the local OBEX server.
    /// `headers` are the informational headers provided by the remote OBEX client that describe
    /// the delete request.
    /// Returns `Ok` with optional response headers if accepted.
    /// Returns `Err` with a rejection code and optional headers if rejected.
    async fn delete(&mut self, headers: HeaderSet) -> ObexResult<HeaderSet>;
}

#[cfg(test)]
pub(crate) mod test_utils {
    use super::*;

    use fuchsia_sync::Mutex;
    use futures::channel::oneshot;
    use std::sync::Arc;

    #[derive(Default)]
    struct TestApplicationProfileInner {
        generic_response: Option<ObexResult<HeaderSet>>,
        disconnect_blocker: Option<oneshot::Receiver<()>>,
        get_response: Option<ObexResult<GetResponse>>,
        put_response: Option<ObexResult<HeaderSet>>,
        delete_response: Option<ObexResult<HeaderSet>>,
        received_put_data: Option<(Vec<u8>, HeaderSet)>,
        received_delete_headers: Option<HeaderSet>,
        request_count: usize,
    }

    #[derive(Clone)]
    pub(crate) struct TestApplicationProfile {
        inner: Arc<Mutex<TestApplicationProfileInner>>,
    }

    impl TestApplicationProfile {
        pub fn new() -> Self {
            Self { inner: Arc::new(Mutex::new(Default::default())) }
        }

        pub fn set_response(&self, response: ObexResult<HeaderSet>) {
            (*self.inner.lock()).generic_response = Some(response);
        }

        pub fn block_disconnect(&self) -> oneshot::Sender<()> {
            let (tx, rx) = oneshot::channel();
            (*self.inner.lock()).disconnect_blocker = Some(rx);
            tx
        }

        pub fn set_get_response(&self, response: GetResponse) {
            (*self.inner.lock()).get_response = Some(Ok(response));
        }

        pub fn set_put_response(&self, response: ObexResult<HeaderSet>) {
            (*self.inner.lock()).put_response = Some(response);
        }

        pub fn set_delete_response(&self, response: ObexResult<HeaderSet>) {
            (*self.inner.lock()).delete_response = Some(response);
        }

        pub fn put_data(&self) -> (Vec<u8>, HeaderSet) {
            (*self.inner.lock()).received_put_data.take().expect("expect data")
        }

        pub fn delete_headers(&self) -> HeaderSet {
            (*self.inner.lock()).received_delete_headers.take().expect("expect delete headers")
        }

        pub fn request_count(&self) -> usize {
            self.inner.lock().request_count
        }
    }

    #[async_trait]
    impl ObexServerHandler for TestApplicationProfile {
        async fn connect(&mut self, _headers: HeaderSet) -> ObexResult<HeaderSet> {
            // Defaults to rejecting with `MethodNotAllowed`.
            let mut inner = self.inner.lock();
            inner.request_count += 1;
            inner
                .generic_response
                .take()
                .unwrap_or_else(|| Err((ResponseCode::MethodNotAllowed, HeaderSet::new())))
        }

        async fn disconnect(&mut self, _headers: HeaderSet) -> HeaderSet {
            // Disconnect cannot be rejected so just take the response headers if they exist or
            // default to returning an empty HeaderSet.
            let (blocker, response) = {
                let mut inner = self.inner.lock();
                inner.request_count += 1;
                let response = match inner.generic_response.take() {
                    Some(Ok(headers)) => headers,
                    _ => HeaderSet::new(),
                };
                (inner.disconnect_blocker.take(), response)
            };
            if let Some(blocker) = blocker {
                let _ = blocker.await;
            }
            response
        }

        async fn set_path(
            &mut self,
            _headers: HeaderSet,
            _backup: bool,
            _create: bool,
        ) -> ObexResult<HeaderSet> {
            // Defaults to rejecting with `Forbidden`.
            let mut inner = self.inner.lock();
            inner.request_count += 1;
            inner
                .generic_response
                .take()
                .unwrap_or_else(|| Err((ResponseCode::Forbidden, HeaderSet::new())))
        }

        async fn get_info(&mut self, _headers: HeaderSet) -> ObexResult<HeaderSet> {
            let mut inner = self.inner.lock();
            inner.request_count += 1;
            inner
                .generic_response
                .take()
                .unwrap_or_else(|| Err((ResponseCode::NotFound, HeaderSet::new())))
        }

        async fn get_data(&mut self, _headers: HeaderSet) -> ObexResult<GetResponse> {
            let mut inner = self.inner.lock();
            inner.request_count += 1;
            inner
                .get_response
                .take()
                .unwrap_or_else(|| Err((ResponseCode::NotImplemented, HeaderSet::new())))
        }

        async fn put(&mut self, data: Vec<u8>, headers: HeaderSet) -> ObexResult<HeaderSet> {
            let mut inner = self.inner.lock();
            inner.request_count += 1;
            inner.received_put_data = Some((data, headers));
            inner
                .put_response
                .take()
                .unwrap_or_else(|| Err((ResponseCode::NotImplemented, HeaderSet::new())))
        }

        async fn delete(&mut self, headers: HeaderSet) -> ObexResult<HeaderSet> {
            let mut inner = self.inner.lock();
            inner.request_count += 1;
            inner.received_delete_headers = Some(headers);
            inner
                .delete_response
                .take()
                .unwrap_or_else(|| Err((ResponseCode::NotImplemented, HeaderSet::new())))
        }
    }
}
