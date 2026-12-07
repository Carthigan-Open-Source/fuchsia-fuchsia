// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fuchsia-aligned FIDL protocol endpoint wrappers (`ClientEnd`, `ServerEnd`),
//! marker traits (`ProtocolMarker`, `DiscoverableProtocolMarker`,
//! `SynchronousProxy`), and channel endpoint creation helpers, mirroring
//! upstream `src/lib/fidl/rust/fidl/src/endpoints.rs`.

use core::marker::PhantomData;

use vx_zx::{AsHandleRef, Channel, Handle, HandleBased, HandleRef, NullableHandle, Peered, Status};

/// A marker for a particular FIDL protocol.
pub trait ProtocolMarker: Sized + 'static {
    /// The type of the structure against which synchronous FIDL requests are made.
    type SynchronousProxy: SynchronousProxy;

    /// The name of the protocol suitable for debug purposes.
    const DEBUG_NAME: &'static str;
}

/// A marker for a particular FIDL protocol that is also `@discoverable`.
pub trait DiscoverableProtocolMarker: ProtocolMarker {
    /// The name of the protocol (used for `/svc` service lookup and discovery).
    const PROTOCOL_NAME: &'static str = <Self as ProtocolMarker>::DEBUG_NAME;
}

/// A type which allows querying a remote FIDL server synchronously over a [`Channel`].
pub trait SynchronousProxy: Sized {
    /// Construct a synchronous proxy over the given [`Channel`].
    fn from_channel(channel: Channel) -> Self;

    /// Consume the proxy and return its underlying [`Channel`].
    fn into_channel(self) -> Channel;

    /// Borrow the proxy's underlying [`Channel`].
    fn as_channel(&self) -> &Channel;
}

/// The client end of a FIDL connection.
#[curry::stable(handle_leaf)]
#[repr(transparent)]
pub struct ClientEnd<T: ProtocolMarker> {
    inner: Channel,
    phantom: PhantomData<T>,
}

impl<T: ProtocolMarker> ClientEnd<T> {
    /// Create a new client endpoint from the provided [`Channel`].
    #[inline(always)]
    pub const fn new(inner: Channel) -> Self {
        Self { inner, phantom: PhantomData }
    }

    /// Extract the underlying [`Channel`].
    #[inline(always)]
    pub fn into_channel(self) -> Channel {
        self.inner
    }

    /// Borrow the underlying [`Channel`].
    #[inline(always)]
    pub const fn as_channel(&self) -> &Channel {
        &self.inner
    }

    /// Borrow the underlying [`Channel`] (upstream `ClientEnd::channel` alias).
    #[inline(always)]
    pub const fn channel(&self) -> &Channel {
        &self.inner
    }

    /// Convert this `ClientEnd` into a synchronous proxy for `T`.
    #[inline(always)]
    pub fn into_sync_proxy(self) -> T::SynchronousProxy {
        T::SynchronousProxy::from_channel(self.inner)
    }
}

impl<T: ProtocolMarker> AsHandleRef for ClientEnd<T> {
    #[inline(always)]
    fn as_handle_ref(&self) -> HandleRef<'_> {
        self.inner.as_handle_ref()
    }
}

impl<T: ProtocolMarker> Peered for ClientEnd<T> {}

impl<T: ProtocolMarker> From<Channel> for ClientEnd<T> {
    #[inline(always)]
    fn from(channel: Channel) -> Self {
        Self::new(channel)
    }
}

impl<T: ProtocolMarker> From<ClientEnd<T>> for Channel {
    #[inline(always)]
    fn from(client: ClientEnd<T>) -> Self {
        client.into_channel()
    }
}

impl<T: ProtocolMarker> From<NullableHandle> for ClientEnd<T> {
    #[inline(always)]
    fn from(handle: NullableHandle) -> Self {
        Self::new(Channel::from(handle))
    }
}

impl<T: ProtocolMarker> From<ClientEnd<T>> for NullableHandle {
    #[inline(always)]
    fn from(client: ClientEnd<T>) -> Self {
        client.into_channel().into()
    }
}

impl<T: ProtocolMarker> From<Handle> for ClientEnd<T> {
    #[inline(always)]
    fn from(handle: Handle) -> Self {
        Self::new(Channel::from(handle))
    }
}

impl<T: ProtocolMarker> TryFrom<ClientEnd<T>> for Handle {
    type Error = Status;

    #[inline(always)]
    fn try_from(client: ClientEnd<T>) -> Result<Self, Status> {
        Handle::try_from(client.into_channel())
    }
}

impl<T: ProtocolMarker> HandleBased for ClientEnd<T> {}

/// The server end of a FIDL connection.
#[curry::stable(handle_leaf)]
#[repr(transparent)]
pub struct ServerEnd<T: ProtocolMarker> {
    inner: Channel,
    phantom: PhantomData<T>,
}

impl<T: ProtocolMarker> ServerEnd<T> {
    /// Create a new server endpoint from the provided [`Channel`].
    #[inline(always)]
    pub const fn new(inner: Channel) -> Self {
        Self { inner, phantom: PhantomData }
    }

    /// Wrap an owned non-null [`Handle`] as a `ServerEnd<T>`.
    #[inline(always)]
    pub fn from_non_null_handle(handle: Handle) -> Self {
        Self::new(Channel::from(handle))
    }

    /// Extract the underlying [`Channel`].
    #[inline(always)]
    pub fn into_channel(self) -> Channel {
        self.inner
    }

    /// Borrow the underlying [`Channel`].
    #[inline(always)]
    pub const fn as_channel(&self) -> &Channel {
        &self.inner
    }

    /// Borrow the underlying [`Channel`] (upstream `ServerEnd::channel` alias).
    #[inline(always)]
    pub const fn channel(&self) -> &Channel {
        &self.inner
    }

    /// Unwrap into an untyped [`NullableHandle`].
    #[inline(always)]
    pub fn into_nullable_handle(self) -> NullableHandle {
        self.inner.into_handle()
    }

    /// Unwrap into a guaranteed non-null [`Handle`], returning `Err(Status::BAD_HANDLE)`
    /// if the underlying handle is invalid.
    #[inline(always)]
    pub fn try_into_handle(self) -> Result<Handle, Status> {
        Handle::try_from(self.inner)
    }
}

impl<T: ProtocolMarker> AsHandleRef for ServerEnd<T> {
    #[inline(always)]
    fn as_handle_ref(&self) -> HandleRef<'_> {
        self.inner.as_handle_ref()
    }
}

impl<T: ProtocolMarker> Peered for ServerEnd<T> {}

impl<T: ProtocolMarker> From<Channel> for ServerEnd<T> {
    #[inline(always)]
    fn from(channel: Channel) -> Self {
        Self::new(channel)
    }
}

impl<T: ProtocolMarker> From<ServerEnd<T>> for Channel {
    #[inline(always)]
    fn from(server: ServerEnd<T>) -> Self {
        server.into_channel()
    }
}

impl<T: ProtocolMarker> From<NullableHandle> for ServerEnd<T> {
    #[inline(always)]
    fn from(handle: NullableHandle) -> Self {
        Self::new(Channel::from(handle))
    }
}

impl<T: ProtocolMarker> From<ServerEnd<T>> for NullableHandle {
    #[inline(always)]
    fn from(server: ServerEnd<T>) -> Self {
        server.into_channel().into()
    }
}

impl<T: ProtocolMarker> From<Handle> for ServerEnd<T> {
    #[inline(always)]
    fn from(handle: Handle) -> Self {
        Self::new(Channel::from(handle))
    }
}

impl<T: ProtocolMarker> TryFrom<ServerEnd<T>> for Handle {
    type Error = Status;

    #[inline(always)]
    fn try_from(server: ServerEnd<T>) -> Result<Self, Status> {
        Handle::try_from(server.into_channel())
    }
}

impl<T: ProtocolMarker> HandleBased for ServerEnd<T> {}

/// Create connected `(ClientEnd<T>, ServerEnd<T>)` channel endpoints.
#[inline(always)]
pub fn create_endpoints<T: ProtocolMarker>() -> Result<(ClientEnd<T>, ServerEnd<T>), Status> {
    let (client, server) = Channel::create()?;
    Ok((ClientEnd::new(client), ServerEnd::new(server)))
}

/// Create a synchronous client proxy and a connected [`ServerEnd<T>`].
#[inline(always)]
pub fn create_sync_proxy<T: ProtocolMarker>() -> Result<(T::SynchronousProxy, ServerEnd<T>), Status>
{
    let (client, server) = create_endpoints::<T>()?;
    Ok((client.into_sync_proxy(), server))
}
