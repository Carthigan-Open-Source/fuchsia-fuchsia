// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Non-blocking proxy traits and typed endpoint creation helpers.

use vx_fidl::endpoints::{
    ClientEnd, ProtocolMarker, ServerEnd, SynchronousProxy, create_endpoints,
};
use vx_zx::{Channel, Status};

/// A typed FIDL client proxy that executes two-way calls non-blockingly via
/// [`crate::AsyncClient`] without ever calling blocking `zx_channel_call`.
pub trait AsyncProxy: Sized {
    /// Construct an async proxy over the given [`Channel`].
    fn from_channel(channel: Channel) -> Self;

    /// Consume the proxy and return its underlying [`Channel`].
    fn into_channel(self) -> Channel;

    /// Borrow the proxy's underlying [`Channel`].
    fn as_channel(&self) -> &Channel;
}

/// Placeholder [`SynchronousProxy`] type used by async-only generated FIDL
/// crates (where blocking `SynchronousProxy` methods are intentionally omitted).
#[curry::stable(handle_leaf)]
#[repr(transparent)]
pub struct NoSyncProxy(Channel);

impl SynchronousProxy for NoSyncProxy {
    #[inline(always)]
    fn from_channel(channel: Channel) -> Self {
        Self(channel)
    }

    #[inline(always)]
    fn into_channel(self) -> Channel {
        self.0
    }

    #[inline(always)]
    fn as_channel(&self) -> &Channel {
        &self.0
    }
}

/// Extension of [`ProtocolMarker`] linking a FIDL protocol to its generated
/// non-blocking [`AsyncProxy`].
pub trait AsyncProtocolMarker: ProtocolMarker {
    /// The non-blocking client proxy type for this protocol.
    type AsyncProxy: AsyncProxy;
}

/// Convert a typed [`ClientEnd<T>`] into its non-blocking [`AsyncProtocolMarker::AsyncProxy`].
#[inline(always)]
pub fn into_async_proxy<T: AsyncProtocolMarker>(end: ClientEnd<T>) -> T::AsyncProxy {
    T::AsyncProxy::from_channel(end.into_channel())
}

/// Create a connected `(T::AsyncProxy, ServerEnd<T>)` pair without ever using
/// blocking `zx_channel_call`.
#[inline(always)]
pub fn create_async_proxy<T: AsyncProtocolMarker>() -> Result<(T::AsyncProxy, ServerEnd<T>), Status>
{
    let (client, server) = create_endpoints::<T>()?;
    Ok((into_async_proxy(client), server))
}
