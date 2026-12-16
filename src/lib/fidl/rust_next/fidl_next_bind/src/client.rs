// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::future::Future;
use core::marker::PhantomData;
use core::ops::Deref;
use core::pin::Pin;

use fidl_next_protocol::{
    self as protocol, ClientHandler, LocalClientHandler, Message, ProtocolError, Transport,
};

use crate::{ClientEnd, HasConnectionHandles, HasTransport};

/// A strongly typed client.
#[repr(transparent)]
pub struct Client<P, T: Transport = <P as HasTransport>::Transport> {
    client: protocol::Client<T>,
    _protocol: PhantomData<P>,
}

unsafe impl<P, T> Send for Client<P, T>
where
    T: Transport,
    protocol::Client<T>: Send,
{
}

impl<P, T: Transport> Client<P, T> {
    /// Creates a new client handle from an untyped client handle.
    pub fn from_untyped(client: protocol::Client<T>) -> Self {
        Self { client, _protocol: PhantomData }
    }

    /// Closes the channel from the client end.
    pub fn close(&self) {
        self.client.close();
    }
}

impl<P, T: Transport> Clone for Client<P, T> {
    fn clone(&self) -> Self {
        Self { client: self.client.clone(), _protocol: PhantomData }
    }
}

impl<P: HasConnectionHandles<T>, T: Transport> Deref for Client<P, T> {
    type Target = P::Client;

    fn deref(&self) -> &Self::Target {
        // SAFETY: `P::Client` is a `#[repr(transparent)]` wrapper around
        // `Client<T>`.
        unsafe { &*(self as *const Self).cast::<P::Client>() }
    }
}

/// A protocol which dispatches incoming client messages to a local handler.
///
/// This is a variant of [`DispatchClientMessage`] that does not require
/// implementing `Send` and only supports local-thread executors.
pub trait DispatchLocalClientMessage<H, T: Transport>: Sized + 'static {
    /// Handles a received client event with the given handler.
    fn on_event(
        handler: &mut H,
        message: Message<T>,
    ) -> impl Future<Output = Result<(), ProtocolError<T::Error>>>;
}

/// A protocol which dispatches incoming client messages to a handler.
pub trait DispatchClientMessage<H: Send, T: Transport>: Sized + 'static {
    /// Handles a received client event with the given handler.
    fn on_event(
        handler: &mut H,
        message: Message<T>,
    ) -> impl Future<Output = Result<(), ProtocolError<T::Error>>> + Send;
}

/// An adapter for a client protocol handler.
pub struct ClientHandlerToProtocolAdapter<P, H> {
    handler: H,
    _protocol: PhantomData<P>,
}

unsafe impl<P, H> Send for ClientHandlerToProtocolAdapter<P, H> where H: Send {}

impl<P, H> ClientHandlerToProtocolAdapter<P, H> {
    /// Creates a new protocol client handler from a supported handler.
    pub fn from_untyped(handler: H) -> Self {
        Self { handler, _protocol: PhantomData }
    }
}

impl<P, H, T> LocalClientHandler<T> for ClientHandlerToProtocolAdapter<P, H>
where
    P: DispatchLocalClientMessage<H, T>,
    T: Transport,
{
    fn on_event(
        &mut self,
        message: Message<T>,
    ) -> impl Future<Output = Result<(), ProtocolError<T::Error>>> {
        P::on_event(&mut self.handler, message)
    }
}

impl<P, H, T> ClientHandler<T> for ClientHandlerToProtocolAdapter<P, H>
where
    P: DispatchClientMessage<H, T>,
    H: Send,
    T: Transport,
{
    fn on_event(
        &mut self,
        message: Message<T>,
    ) -> impl Future<Output = Result<(), ProtocolError<T::Error>>> + Send {
        P::on_event(&mut self.handler, message)
    }
}

/// A strongly typed client dispatcher.
pub struct ClientDispatcher<P, T: Transport = <P as HasTransport>::Transport> {
    dispatcher: protocol::ClientDispatcher<T>,
    _protocol: PhantomData<P>,
}

unsafe impl<P, T> Send for ClientDispatcher<P, T>
where
    T: Transport,
    protocol::Client<T>: Send,
{
}

impl<P, T: Transport> ClientDispatcher<P, T> {
    /// Creates a new client from a client end.
    pub fn new(client_end: ClientEnd<P, T>) -> Self {
        Self {
            dispatcher: protocol::ClientDispatcher::new(client_end.into_untyped()),
            _protocol: PhantomData,
        }
    }

    /// Returns the dispatcher's client.
    pub fn client(&self) -> Client<P, T> {
        Client::from_untyped(self.dispatcher.client())
    }

    /// Creates a new client from an untyped client.
    pub fn from_untyped(dispatcher: protocol::ClientDispatcher<T>) -> Self {
        Self { dispatcher, _protocol: PhantomData }
    }

    /// Runs the client with the provided handler.
    pub async fn run<H>(self, handler: H) -> Result<H, ProtocolError<T::Error>>
    where
        P: DispatchClientMessage<H, T>,
        H: Send,
    {
        self.dispatcher
            .run(ClientHandlerToProtocolAdapter { handler, _protocol: PhantomData::<P> })
            .await
            .map(|adapter| adapter.handler)
    }

    /// Runs the client locally with the provided handler.
    pub async fn run_local<H>(self, handler: H) -> Result<H, ProtocolError<T::Error>>
    where
        P: DispatchLocalClientMessage<H, T>,
    {
        self.dispatcher
            .run_local(ClientHandlerToProtocolAdapter { handler, _protocol: PhantomData::<P> })
            .await
            .map(|adapter| adapter.handler)
    }

    /// Runs the client, ignoring any incoming events.
    pub fn run_client<'a>(
        self,
    ) -> impl Future<Output = Result<(), ProtocolError<T::Error>>> + Send + 'a
    where
        P: DispatchClientMessage<IgnoreEvents, T>,
        T: 'a,
    {
        // Forward to the protocol-independent `run_erased_client` so rustc reveals a `P`-free
        // concrete future during monomorphization (rustc currently requires all in-scope type
        // parameters in `use<...>`).
        run_erased_client(self.dispatcher, ErasedIgnoreEvents::new::<P>())
    }
}

/// A handler which ignores incoming events.
pub struct IgnoreEvents;

type ErasedOnEventFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<(), ProtocolError<<T as Transport>::Error>>> + Send + 'a>>;

/// Type-erased [`IgnoreEvents`] client handler.
///
/// Do not use this type outside of this crate.
#[doc(hidden)]
pub struct ErasedIgnoreEvents<'a, T: Transport> {
    on_event: fn(Message<T>) -> ErasedOnEventFuture<'a, T>,
}

impl<'a, T: Transport> ErasedIgnoreEvents<'a, T> {
    pub(crate) fn new<P>() -> Self
    where
        P: DispatchClientMessage<IgnoreEvents, T>,
        T: 'a,
    {
        Self { on_event: erased_ignore_event::<P, T> }
    }
}

impl<'a, T: Transport> ClientHandler<T> for ErasedIgnoreEvents<'a, T> {
    fn on_event(
        &mut self,
        message: Message<T>,
    ) -> impl Future<Output = Result<(), ProtocolError<T::Error>>> + Send {
        (self.on_event)(message)
    }
}

fn erased_ignore_event<'a, P, T>(message: Message<T>) -> ErasedOnEventFuture<'a, T>
where
    P: DispatchClientMessage<IgnoreEvents, T>,
    T: Transport + 'a,
{
    Box::pin(async move {
        let mut handler = IgnoreEvents;
        P::on_event(&mut handler, message).await
    })
}

pub(crate) async fn run_erased_client<'a, T: Transport>(
    dispatcher: protocol::ClientDispatcher<T>,
    handler: ErasedIgnoreEvents<'a, T>,
) -> Result<(), ProtocolError<T::Error>> {
    dispatcher.run(handler).await.map(|_| ())
}

#[cfg(all(test, feature = "fasync"))]
mod tests {
    use fidl_next_codec::{AsDecoderExt as _, wire};
    use fidl_next_protocol::{
        self as protocol, Flexibility, Message, ProtocolError, ServerHandler, Transport,
    };
    use fuchsia_async as fasync;

    use crate::fuchsia_async::Mpsc;
    use crate::{ClientDispatcher, DispatchClientMessage, IgnoreEvents};

    const TWO_WAY_ORDINAL: u64 = 1;
    const KNOWN_EVENT_ORDINAL: u64 = 2;
    const UNKNOWN_FLEXIBLE_EVENT_ORDINAL: u64 = 3;
    const UNKNOWN_STRICT_EVENT_ORDINAL: u64 = 4;

    struct OpenProtocol;

    impl<T: Transport> DispatchClientMessage<IgnoreEvents, T> for OpenProtocol {
        async fn on_event(
            _handler: &mut IgnoreEvents,
            mut message: Message<T>,
        ) -> Result<(), ProtocolError<T::Error>> {
            match *message.header().ordinal {
                KNOWN_EVENT_ORDINAL => {
                    message.into_decoded::<wire::Uint64>().map(|_| ()).map_err(|error| {
                        ProtocolError::InvalidMessage { ordinal: KNOWN_EVENT_ORDINAL, error }
                    })
                }
                ordinal => {
                    if matches!(message.header().flexibility(), Flexibility::Strict) {
                        Err(ProtocolError::UnknownOrdinal(ordinal))
                    } else {
                        Ok(())
                    }
                }
            }
        }
    }

    struct ClosedProtocol;

    impl<T: Transport> DispatchClientMessage<IgnoreEvents, T> for ClosedProtocol {
        async fn on_event(
            _handler: &mut IgnoreEvents,
            mut message: Message<T>,
        ) -> Result<(), ProtocolError<T::Error>> {
            match *message.header().ordinal {
                KNOWN_EVENT_ORDINAL => {
                    message.into_decoded::<wire::Uint64>().map(|_| ()).map_err(|error| {
                        ProtocolError::InvalidMessage { ordinal: KNOWN_EVENT_ORDINAL, error }
                    })
                }
                ordinal => Err(ProtocolError::UnknownOrdinal(ordinal)),
            }
        }
    }

    struct EchoServer;

    impl<T: Transport> ServerHandler<T> for EchoServer {
        async fn on_one_way(&mut self, _: Message<T>) -> Result<(), ProtocolError<T::Error>> {
            Ok(())
        }

        async fn on_two_way(
            &mut self,
            message: Message<T>,
            responder: protocol::Responder<T>,
        ) -> Result<(), ProtocolError<T::Error>> {
            let value =
                message.into_decoded::<wire::Uint64>().expect("decode request").into_natural();
            responder
                .respond::<wire::Uint64>(TWO_WAY_ORDINAL, Flexibility::Strict, value + 1)
                .expect("encode response")
                .await
                .expect("send response");
            Ok(())
        }
    }

    #[fasync::run_singlethreaded(test)]
    async fn run_client_handles_two_way_and_ignores_known_and_unknown_flexible_events() {
        let (client_end, server_end) = Mpsc::new::<OpenProtocol>();
        let (client, client_task) = client_end.spawn_full();

        let server_dispatcher = protocol::ServerDispatcher::new(server_end.into_untyped());
        let server = server_dispatcher.server();
        let server_task = fasync::Task::spawn(server_dispatcher.run(EchoServer));

        server
            .send_event::<wire::Uint64>(KNOWN_EVENT_ORDINAL, Flexibility::Strict, 99u64)
            .expect("encode known event")
            .await
            .expect("send known event");
        server
            .send_event::<wire::Unit>(UNKNOWN_FLEXIBLE_EVENT_ORDINAL, Flexibility::Flexible, ())
            .expect("encode unknown flexible event")
            .await
            .expect("send unknown flexible event");

        let response = client
            .client
            .send_two_way::<wire::Uint64>(TWO_WAY_ORDINAL, Flexibility::Strict, 41u64)
            .expect("encode request")
            .await
            .expect("send request")
            .await
            .expect("receive response")
            .into_decoded::<wire::Uint64>()
            .expect("decode response")
            .into_natural();
        assert_eq!(response, 42);

        client.close();
        drop(client);
        client_task.await.expect("client task panicked").expect("client failed");
        let _: EchoServer = server_task.await.expect("server failed");
    }

    #[fasync::run_singlethreaded(test)]
    async fn run_client_rejects_unknown_strict_event_on_open_protocol() {
        let (client_end, server_end) = Mpsc::new::<OpenProtocol>();
        let client_dispatcher = ClientDispatcher::new(client_end);
        let client = client_dispatcher.client();
        let client_task = fasync::Task::spawn(client_dispatcher.run_client());

        let server_dispatcher = protocol::ServerDispatcher::new(server_end.into_untyped());
        let server = server_dispatcher.server();
        let server_task = fasync::Task::spawn(server_dispatcher.run(EchoServer));

        server
            .send_event::<wire::Unit>(UNKNOWN_STRICT_EVENT_ORDINAL, Flexibility::Strict, ())
            .expect("encode unknown strict event")
            .await
            .expect("send unknown strict event");

        let result = client_task.await;
        assert!(
            matches!(result, Err(ProtocolError::UnknownOrdinal(UNKNOWN_STRICT_EVENT_ORDINAL))),
            "expected UnknownOrdinal({UNKNOWN_STRICT_EVENT_ORDINAL}), got {result:?}"
        );

        drop(client);
        server.close();
        let _: EchoServer = server_task.await.expect("server failed");
    }

    #[fasync::run_singlethreaded(test)]
    async fn run_client_rejects_unknown_event_on_closed_protocol() {
        let (client_end, server_end) = Mpsc::new::<ClosedProtocol>();
        let (client, client_task) = client_end.spawn_full();

        let server_dispatcher = protocol::ServerDispatcher::new(server_end.into_untyped());
        let server = server_dispatcher.server();
        let server_task = fasync::Task::spawn(server_dispatcher.run(EchoServer));

        server
            .send_event::<wire::Uint64>(KNOWN_EVENT_ORDINAL, Flexibility::Strict, 7u64)
            .expect("encode known event")
            .await
            .expect("send known event");
        server
            .send_event::<wire::Unit>(UNKNOWN_FLEXIBLE_EVENT_ORDINAL, Flexibility::Flexible, ())
            .expect("encode unknown event")
            .await
            .expect("send unknown event");

        let result = client_task.await.expect("client task panicked");
        assert!(
            matches!(result, Err(ProtocolError::UnknownOrdinal(UNKNOWN_FLEXIBLE_EVENT_ORDINAL))),
            "expected UnknownOrdinal({UNKNOWN_FLEXIBLE_EVENT_ORDINAL}), got {result:?}"
        );

        drop(client);
        server.close();
        let _: EchoServer = server_task.await.expect("server failed");
    }
}
