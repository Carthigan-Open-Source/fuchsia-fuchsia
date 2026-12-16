// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fuchsia-specific FIDL bindings.

#[cfg(feature = "fasync")]
use fidl_next_protocol as protocol;
use zx::Channel;

#[cfg(feature = "fasync")]
use crate::client::{ErasedIgnoreEvents, run_erased_client};
use crate::{ClientEnd, ServerEnd};
#[cfg(feature = "fasync")]
use crate::{
    Executor as _, HandlerJoinHandle, HasExecutor, RunsTransport, fuchsia_async::FuchsiaAsync,
};

/// Creates a `ClientEnd` and `ServerEnd` for the given protocol over Zircon channels.
pub fn create_channel<P>() -> (ClientEnd<P, zx::Channel>, ServerEnd<P, zx::Channel>) {
    let (client_end, server_end) = Channel::create();
    (ClientEnd::from_untyped(client_end), ServerEnd::from_untyped(server_end))
}

#[cfg(feature = "fasync")]
impl RunsTransport<Channel> for FuchsiaAsync {}

#[cfg(feature = "fasync")]
impl HasExecutor for Channel {
    type Executor = FuchsiaAsync;

    fn executor(&self) -> Self::Executor {
        FuchsiaAsync
    }

    fn __internal_spawn_erased_client(
        self,
        handler: ErasedIgnoreEvents<'static, Self>,
    ) -> (protocol::Client<Self>, HandlerJoinHandle<Self, ()>) {
        let dispatcher = protocol::ClientDispatcher::new(self);
        let client = dispatcher.client();
        (client, FuchsiaAsync.spawn(run_erased_client(dispatcher, handler)))
    }
}
