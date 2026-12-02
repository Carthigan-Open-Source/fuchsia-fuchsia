// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Result;
use futures::io::{AsyncRead, AsyncWrite};
use std::future::Future;
use std::net::SocketAddr;
use thiserror::Error;

///////////////////////////////////////////////////////////////////////////////
// Factory
//

#[derive(Debug, Error)]
pub enum InterfaceFactoryError {
    #[error("USB discovery error: {0}")]
    Usb(#[from] usb_fastboot_discovery::UsbDiscoveryError),

    #[error("{}", .0)]
    InterfaceOpenError(#[from] anyhow::Error),
    #[error("{}", .0)]
    RediscoverTargetError(String),
    #[error("When rediscovering target: {}, expected target to be rediscovered in Fastboot mode. Got: {}", .0, .1)]
    RediscoverTargetNotInFastboot(String, String),
    #[error("When rediscovering target: {}, expected target to be rediscovered in Fastboot over {} mode. Got: {}", .0, .1, .2)]
    RediscoverTargetNotInCorrectTransport(String, String, String),
    #[error("Could not connect via {} to fastboot address: {} after {} tries", .0, .1, .2)]
    ConnectionError(String, SocketAddr, u64),
}

pub trait InterfaceFactoryBase<T: AsyncRead + AsyncWrite + Unpin + Send> {
    fn open(&mut self) -> impl Future<Output = Result<T, InterfaceFactoryError>> + Send;
    fn close(&self) -> impl Future<Output = ()> + Send;
    fn rediscover(&mut self) -> impl Future<Output = Result<(), InterfaceFactoryError>> + Send;

    /// Returns whether automatic GBL background storage tasks (`oem gbl-enable-async-task`) are
    /// supported over this transport (enabled by default on TCP and USB transports; disabled on
    /// UDP). Can be overridden via `fastboot.flash.gbl_async` in `ffx_config`.
    fn supports_gbl_async_tasks(&self) -> bool {
        false
    }

    /// Returns whether dropping and reopening this transport via `reconnect()` resets the target's
    /// fastboot session back to a clean command state, making mid-stream retry safe.
    ///
    /// True for session-oriented network transports (TCP, UDP). False for USB, where closing the
    /// host `usbfs` handle does not reset the target's `DATA` receive state and `rediscover()`'s
    /// `getvar:version` probe would inject command bytes into an active `DATA` stream.
    fn resets_session_on_reconnect(&self) -> bool {
        false
    }
}

pub trait InterfaceFactory<T: AsyncRead + AsyncWrite + Unpin + Send>:
    std::fmt::Debug + InterfaceFactoryBase<T> + Send
{
}
