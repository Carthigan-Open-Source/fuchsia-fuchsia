// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Result;
use futures::io::{AsyncRead, AsyncWrite};
use safe_string::TermSafe;
use std::future::Future;
use std::net::SocketAddr;
use thiserror::Error;

///////////////////////////////////////////////////////////////////////////////
// Factory
//

fn format_reconnect_timeout(last_error: &Option<Box<InterfaceFactoryError>>) -> String {
    match last_error {
        Some(err) => format!("Timed out reconnecting after reboot-fastboot (last error: {err})"),
        None => "Timed out reconnecting after reboot-fastboot".to_string(),
    }
}

/// Errors produced while opening or rediscovering a Fastboot transport interface.
///
/// [`std::fmt::Display`] escapes terminal control characters in target- and transport-derived
/// strings via [`TermSafe::from_str_escaped`]. [`Self::InterfaceOpenError`] intentionally omits
/// `Error::source` so error-chain formatters cannot surface unescaped inner error text.
#[derive(Debug, Error)]
pub enum InterfaceFactoryError {
    #[error("USB discovery error: {0}")]
    Usb(#[from] usb_fastboot_discovery::UsbDiscoveryError),

    #[error("{}", TermSafe::from_str_escaped(.0.to_string()))]
    InterfaceOpenError(anyhow::Error),
    #[error("{}", TermSafe::from_str_escaped(.0))]
    RediscoverTargetError(String),
    #[error(
        "When rediscovering target: {}, expected target to be rediscovered in Fastboot mode. Got: {}",
        TermSafe::from_str_escaped(.0),
        TermSafe::from_str_escaped(.1)
    )]
    RediscoverTargetNotInFastboot(String, String),
    #[error(
        "When rediscovering target: {}, expected target to be rediscovered in Fastboot over {} mode. Got: {}",
        TermSafe::from_str_escaped(.0),
        TermSafe::from_str_escaped(.1),
        TermSafe::from_str_escaped(.2)
    )]
    RediscoverTargetNotInCorrectTransport(String, String, String),
    #[error(
        "Could not connect via {} to fastboot address: {} after {} tries",
        TermSafe::from_str_escaped(.0),
        .1,
        .2
    )]
    ConnectionError(String, SocketAddr, u64),
    #[error("{}", format_reconnect_timeout(.last_error))]
    ReconnectTimeout { last_error: Option<Box<InterfaceFactoryError>> },
}

impl From<anyhow::Error> for InterfaceFactoryError {
    fn from(err: anyhow::Error) -> Self {
        Self::InterfaceOpenError(err)
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn test_interface_factory_errors_escape_control_characters() {
        let not_fb = InterfaceFactoryError::RediscoverTargetNotInFastboot(
            "node\x1b[31m".into(),
            "state\nfake".into(),
        );
        assert_eq!(
            not_fb.to_string(),
            "When rediscovering target: node\\u{1b}[31m, expected target to be rediscovered in Fastboot mode. Got: state\\nfake"
        );

        let wrong_transport = InterfaceFactoryError::RediscoverTargetNotInCorrectTransport(
            "node\r".into(),
            "TCP\x07".into(),
            "UDP\u{009b}H".into(),
        );
        assert_eq!(
            wrong_transport.to_string(),
            "When rediscovering target: node\\r, expected target to be rediscovered in Fastboot over TCP\\u{7} mode. Got: UDP\\u{9b}H"
        );

        let conn_err = InterfaceFactoryError::ConnectionError(
            "TCP\x1b[2J".into(),
            "127.0.0.1:5554".parse().unwrap(),
            3,
        );
        assert_eq!(
            conn_err.to_string(),
            "Could not connect via TCP\\u{1b}[2J to fastboot address: 127.0.0.1:5554 after 3 tries"
        );

        let rediscover_err =
            InterfaceFactoryError::RediscoverTargetError("bad\x1b[31m\nforged".into());
        assert_eq!(rediscover_err.to_string(), "bad\\u{1b}[31m\\nforged");

        let open_err = InterfaceFactoryError::from(anyhow::anyhow!("open\x1b[2J\u{009b}H"));
        assert_eq!(open_err.to_string(), "open\\u{1b}[2J\\u{9b}H");
        assert!(
            std::error::Error::source(&open_err).is_none(),
            "InterfaceOpenError must not expose unescaped inner source"
        );

        let reconnect_err = InterfaceFactoryError::ReconnectTimeout {
            last_error: Some(Box::new(InterfaceFactoryError::RediscoverTargetError(
                "boot\x1b[31m\nforged".into(),
            ))),
        };
        assert_eq!(
            reconnect_err.to_string(),
            "Timed out reconnecting after reboot-fastboot (last error: boot\\u{1b}[31m\\nforged)"
        );
        assert!(
            std::error::Error::source(&reconnect_err).is_none(),
            "ReconnectTimeout must not expose unescaped inner source"
        );
    }
}
