// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Result;
use chrono::Duration;
use fastboot::command::Command;
use ffx_futures::BoxFuture;
use safe_string::TermSafe;
use tokio::sync::mpsc::Sender;

use crate::stream::StreamCommand;

pub trait FastbootInterface: std::fmt::Debug + Fastboot {}

pub trait Fastboot: Send {
    fn get_var<'a>(&'a mut self, name: &'a str) -> BoxFuture<'a, Result<String, FastbootError>>;

    fn get_all_vars(
        &mut self,
        listener: Sender<Variable>,
    ) -> BoxFuture<'_, Result<(), FastbootError>>;

    fn flash<'a>(
        &'a mut self,
        partition_name: &'a str,
        path: &'a str,
        listener: Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>>;

    fn flash_from_reader<'a>(
        &'a mut self,
        partition_name: &'a str,
        size: u32,
        reader: &'a mut (dyn std::io::Read + Send),
        listener: Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>>;

    fn erase<'a>(&'a mut self, partition_name: &'a str)
    -> BoxFuture<'a, Result<(), FastbootError>>;

    fn boot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>>;

    fn reboot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>>;

    fn reboot_bootloader(
        &mut self,
        listener: Sender<RebootEvent>,
    ) -> BoxFuture<'_, Result<(), FastbootError>>;

    /// Reboots into userspace fastboot and reconnects.
    fn reboot_fastboot(
        &mut self,
        listener: Sender<RebootEvent>,
    ) -> BoxFuture<'_, Result<(), FastbootError>>;

    fn continue_boot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>>;

    /// Continues booting and waits up to `timeout` for a target reply, returning timeout errors
    /// instead of treating them as success.
    fn continue_boot_and_wait(
        &mut self,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<(), FastbootError>>;

    fn get_staged<'a>(&'a mut self, path: &'a str) -> BoxFuture<'a, Result<(), FastbootError>>;

    fn stage<'a>(
        &'a mut self,
        path: &'a str,
        listener: Sender<UploadProgress>,
    ) -> BoxFuture<'a, Result<(), FastbootError>>;

    fn set_active<'a>(&'a mut self, slot: &'a str) -> BoxFuture<'a, Result<(), FastbootError>>;

    /// Sends OEM commands.
    ///
    /// On success returns the OKAY response, and all INFO responses.
    fn oem<'a>(&'a mut self, command: &'a str) -> BoxFuture<'a, Result<(), FastbootError>>;

    /// Sends an OEM command with an explicit response timeout.
    fn oem_with_timeout<'a>(
        &'a mut self,
        command: &'a str,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        self.oem(command)
    }

    /// Returns whether automatic GBL background storage tasks should be enabled when flashing over
    /// this interface.
    fn supports_gbl_async_tasks(&self) -> bool {
        false
    }

    fn stream<'a>(
        &'a mut self,
        partition_name: &'a str,
        stream_command: StreamCommand,
        listener: &'a Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>>;
}

// We sometimes get called with the Box<FastbootInterface> that
// ffx_fastboot_connection_factory::get_fastboot_interface() returns
impl<F: Fastboot + ?Sized> Fastboot for Box<F> {
    fn get_var<'a>(&'a mut self, name: &'a str) -> BoxFuture<'a, Result<String, FastbootError>> {
        (**self).get_var(name)
    }

    fn get_all_vars(
        &mut self,
        listener: Sender<Variable>,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        (**self).get_all_vars(listener)
    }

    fn flash<'a>(
        &'a mut self,
        partition_name: &'a str,
        path: &'a str,
        listener: Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).flash(partition_name, path, listener, timeout)
    }

    fn flash_from_reader<'a>(
        &'a mut self,
        partition_name: &'a str,
        size: u32,
        reader: &'a mut (dyn std::io::Read + Send),
        listener: Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).flash_from_reader(partition_name, size, reader, listener, timeout)
    }

    fn erase<'a>(
        &'a mut self,
        partition_name: &'a str,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).erase(partition_name)
    }

    fn boot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>> {
        (**self).boot()
    }

    fn reboot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>> {
        (**self).reboot()
    }

    fn reboot_bootloader(
        &mut self,
        listener: Sender<RebootEvent>,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        (**self).reboot_bootloader(listener)
    }

    fn reboot_fastboot(
        &mut self,
        listener: Sender<RebootEvent>,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        (**self).reboot_fastboot(listener)
    }

    fn continue_boot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>> {
        (**self).continue_boot()
    }

    fn continue_boot_and_wait(
        &mut self,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        (**self).continue_boot_and_wait(timeout)
    }

    fn get_staged<'a>(&'a mut self, path: &'a str) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).get_staged(path)
    }

    fn stage<'a>(
        &'a mut self,
        path: &'a str,
        listener: Sender<UploadProgress>,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).stage(path, listener)
    }

    fn set_active<'a>(&'a mut self, slot: &'a str) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).set_active(slot)
    }

    fn oem<'a>(&'a mut self, command: &'a str) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).oem(command)
    }

    fn oem_with_timeout<'a>(
        &'a mut self,
        command: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).oem_with_timeout(command, timeout)
    }

    fn supports_gbl_async_tasks(&self) -> bool {
        (**self).supports_gbl_async_tasks()
    }

    fn stream<'a>(
        &'a mut self,
        partition_name: &'a str,
        stream_command: StreamCommand,
        listener: &'a Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).stream(partition_name, stream_command, listener, timeout)
    }
}

impl<F: FastbootInterface + ?Sized> FastbootInterface for Box<F> {}

impl<F: Fastboot + ?Sized> Fastboot for &mut F {
    fn get_var<'a>(&'a mut self, name: &'a str) -> BoxFuture<'a, Result<String, FastbootError>> {
        (**self).get_var(name)
    }

    fn get_all_vars(
        &mut self,
        listener: Sender<Variable>,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        (**self).get_all_vars(listener)
    }

    fn flash<'a>(
        &'a mut self,
        partition_name: &'a str,
        path: &'a str,
        listener: Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).flash(partition_name, path, listener, timeout)
    }

    fn flash_from_reader<'a>(
        &'a mut self,
        partition_name: &'a str,
        size: u32,
        reader: &'a mut (dyn std::io::Read + Send),
        listener: Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).flash_from_reader(partition_name, size, reader, listener, timeout)
    }

    fn erase<'a>(
        &'a mut self,
        partition_name: &'a str,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).erase(partition_name)
    }

    fn boot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>> {
        (**self).boot()
    }

    fn reboot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>> {
        (**self).reboot()
    }

    fn reboot_bootloader(
        &mut self,
        listener: Sender<RebootEvent>,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        (**self).reboot_bootloader(listener)
    }

    fn reboot_fastboot(
        &mut self,
        listener: Sender<RebootEvent>,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        (**self).reboot_fastboot(listener)
    }

    fn continue_boot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>> {
        (**self).continue_boot()
    }

    fn continue_boot_and_wait(
        &mut self,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        (**self).continue_boot_and_wait(timeout)
    }

    fn get_staged<'a>(&'a mut self, path: &'a str) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).get_staged(path)
    }

    fn stage<'a>(
        &'a mut self,
        path: &'a str,
        listener: Sender<UploadProgress>,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).stage(path, listener)
    }

    fn set_active<'a>(&'a mut self, slot: &'a str) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).set_active(slot)
    }

    fn oem<'a>(&'a mut self, command: &'a str) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).oem(command)
    }

    fn oem_with_timeout<'a>(
        &'a mut self,
        command: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).oem_with_timeout(command, timeout)
    }

    fn supports_gbl_async_tasks(&self) -> bool {
        (**self).supports_gbl_async_tasks()
    }

    fn stream<'a>(
        &'a mut self,
        partition_name: &'a str,
        stream_command: StreamCommand,
        listener: &'a Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        (**self).stream(partition_name, stream_command, listener, timeout)
    }
}

impl<F: FastbootInterface + ?Sized> FastbootInterface for &mut F {}

#[derive(Debug, PartialEq)]
pub enum RebootEvent {
    OnReboot,
}

#[derive(Debug)]
pub enum UploadProgress {
    OnReady { partition: String, files: u64 },
    OnStarted { size: u64 },
    OnFinished,
    // Note: this is the bytes written by the current operation,
    // not total bytes written.
    OnProgress { bytes_written: u64 },
    OnError { error: anyhow::Error },
}

impl PartialEq for UploadProgress {
    // Can't derive because anyhow::Error isn't PartialEq
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::OnReady { partition: p1, files: f1 },
                Self::OnReady { partition: p2, files: f2 },
            ) => p1 == p2 && f1 == f2,
            (Self::OnStarted { size: s1 }, Self::OnStarted { size: s2 }) => s1 == s2,
            (Self::OnFinished, Self::OnFinished) => true,
            (Self::OnProgress { bytes_written: b1 }, Self::OnProgress { bytes_written: b2 }) => {
                b1 == b2
            }
            (Self::OnError { error: e1 }, Self::OnError { error: e2 }) => {
                e1.to_string() == e2.to_string()
            }
            (_, _) => false,
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Variable {
    pub name: String,
    pub value: String,
}

/// Errors returned by [`FastbootInterface`] operations.
///
/// Variant fields retain raw, unescaped values; [`std::fmt::Display`] escapes terminal control
/// characters in device- and target-derived strings via [`TermSafe::from_str_escaped`].
/// [`Self::Fastboot`] intentionally omits `Error::source` so callers walking error chains cannot
/// surface unescaped inner `fastboot::reply::Reply` text.
#[derive(thiserror::Error, Debug)]
pub enum FastbootError {
    #[error("Fastboot error: {}", TermSafe::from_str_escaped(.0.to_string()))]
    Fastboot(fastboot::FastbootError),

    #[error("Interface factory error: {0}")]
    Factory(#[from] crate::interface_factory::InterfaceFactoryError),

    #[error("Failed to send progress update")]
    ProgressSendError,

    #[error(
        "Unexpected reply from fastboot device for {}: {}",
        TermSafe::from_str_escaped(method),
        TermSafe::from_str_escaped(reply)
    )]
    UnexpectedReply { method: String, reply: String },

    #[error(
        "Failed to set_active slot {}: {}",
        TermSafe::from_str_escaped(slot),
        TermSafe::from_str_escaped(message)
    )]
    SetActiveFailed { slot: String, message: String },

    #[error(
        "Failed to get {}: {}",
        TermSafe::from_str_escaped(variable),
        TermSafe::from_str_escaped(message)
    )]
    GetVariableError { variable: String, message: String },

    #[error(
        "Download of staged file to {} failed: {}",
        TermSafe::from_str_escaped(path),
        TermSafe::from_str_escaped(message)
    )]
    DownloadFailed { path: String, message: String },

    #[error(
        "Failed to oem \"{}\": {}",
        TermSafe::from_str_escaped(command),
        TermSafe::from_str_escaped(message)
    )]
    OemCommandFailed { command: String, message: String },

    #[error("Failed to boot: {}", TermSafe::from_str_escaped(.0))]
    BootFailed(String),

    #[error("Reboot failed: {}", TermSafe::from_str_escaped(.0))]
    RebootFailed(String),

    #[error("Continuing boot failed: {}", TermSafe::from_str_escaped(.0))]
    ContinueBootFailed(String),

    #[error(
        "Failed to erase partition {}: {}",
        TermSafe::from_str_escaped(partition),
        TermSafe::from_str_escaped(message)
    )]
    ErasePartitionFailed { partition: String, message: String },

    #[error("Failed to stage file {}", .0 )]
    StageError(#[from] StageError),

    #[error("Failed to stage file {}", .0 )]
    FlashError(#[from] FlashError),

    #[error("Failed to reboot to bootloader: {}", TermSafe::from_str_escaped(message))]
    RebootBootloaderFailed { message: String },

    #[error("Failed to reboot to userspace fastboot: {}", TermSafe::from_str_escaped(message))]
    RebootFastbootFailed { message: String },

    #[error("Failed to get all variables: {}", TermSafe::from_str_escaped(.0))]
    GetAllVarsFailed(String),

    #[error("Did not write correct number of bytes. Got {:?}. Want {}", written, expected)]
    ShortWrite { written: usize, expected: usize },
}

impl From<fastboot::FastbootError> for FastbootError {
    fn from(err: fastboot::FastbootError) -> Self {
        Self::Fastboot(err)
    }
}

/// Errors returned while flashing a partition over Fastboot.
///
/// [`std::fmt::Display`] escapes terminal control characters in device-supplied strings via
/// [`TermSafe::from_str_escaped`], except [`Self::TimeoutError`] which preserves host-generated
/// newlines. [`Self::Error`] intentionally omits `Error::source` so error-chain formatters do not
/// print unescaped inner errors.
#[derive(thiserror::Error, Debug)]
pub enum FlashError {
    #[error("{}", TermSafe::from_str_escaped(.0.to_string()))]
    Error(anyhow::Error),

    #[error("{}", .0)]
    IoError(#[from] std::io::Error),

    #[error("{}", .0)]
    InvalidFileSize(#[source] std::num::TryFromIntError),

    #[error(
        "Failed to upload {}: {}",
        TermSafe::from_str_escaped(partition),
        TermSafe::from_str_escaped(message)
    )]
    FlashFailed { partition: String, message: String },

    #[error(
        "Stream command '{}' failed: {}",
        TermSafe::from_str_escaped(command.to_string()),
        TermSafe::from_str_escaped(message)
    )]
    StreamFailed { command: Command, message: String },

    #[error("{}", .0)]
    UploadFailed(#[from] StageError),

    /// Host-generated timeout message preserving intentional multi-line guidance from
    /// `fastboot_proxy`.
    #[error("{}", .0)]
    TimeoutError(String),
}

impl From<anyhow::Error> for FlashError {
    fn from(err: anyhow::Error) -> Self {
        Self::Error(err)
    }
}

/// Errors returned while staging a file onto a Fastboot target.
///
/// [`std::fmt::Display`] escapes terminal control characters in path and device error messages via
/// [`TermSafe::from_str_escaped`].
#[derive(thiserror::Error, Debug)]
pub enum StageError {
    #[error("{}", .0)]
    IoError(#[from] std::io::Error),

    #[error("{}", .0)]
    InvalidFileSize(#[source] std::num::TryFromIntError),

    #[error(
        "Failed to upload {}: {}",
        TermSafe::from_str_escaped(path),
        TermSafe::from_str_escaped(message)
    )]
    UploadFailed { path: String, message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn test_fastboot_errors_escape_control_characters() {
        let err = FastbootError::GetVariableError {
            variable: "var\x1b[31m".to_string(),
            message: "bad\x1b[2J\nforged\u{009b}H".to_string(),
        };
        assert_eq!(err.to_string(), "Failed to get var\\u{1b}[31m: bad\\u{1b}[2J\\nforged\\u{9b}H");

        let flash_err = FlashError::FlashFailed {
            partition: "zircon_a".to_string(),
            message: "err\r\x07\x7f".to_string(),
        };
        assert_eq!(flash_err.to_string(), "Failed to upload zircon_a: err\\r\\u{7}\\u{7f}");

        let stage_err = StageError::UploadFailed {
            path: "img\r".to_string(),
            message: "nope\x1b]52;c;YQ==\x07".to_string(),
        };
        assert_eq!(stage_err.to_string(), "Failed to upload img\\r: nope\\u{1b}]52;c;YQ==\\u{7}");

        assert_eq!(
            FastbootError::UnexpectedReply { method: "m\n".into(), reply: "r\x1b[2J".into() }
                .to_string(),
            "Unexpected reply from fastboot device for m\\n: r\\u{1b}[2J"
        );
        assert_eq!(
            FastbootError::SetActiveFailed { slot: "a\r".into(), message: "e\x07".into() }
                .to_string(),
            "Failed to set_active slot a\\r: e\\u{7}"
        );
        assert_eq!(
            FastbootError::DownloadFailed { path: "p\n".into(), message: "m\x1b".into() }
                .to_string(),
            "Download of staged file to p\\n failed: m\\u{1b}"
        );
        assert_eq!(
            FastbootError::OemCommandFailed { command: "c\x1b".into(), message: "m\n".into() }
                .to_string(),
            "Failed to oem \"c\\u{1b}\": m\\n"
        );
        assert_eq!(
            FastbootError::BootFailed("b\x1b".into()).to_string(),
            "Failed to boot: b\\u{1b}"
        );
        assert_eq!(FastbootError::RebootFailed("r\n".into()).to_string(), "Reboot failed: r\\n");
        assert_eq!(
            FastbootError::ContinueBootFailed("c\r".into()).to_string(),
            "Continuing boot failed: c\\r"
        );
        assert_eq!(
            FastbootError::ErasePartitionFailed {
                partition: "p\x07".into(),
                message: "m\x7f".into()
            }
            .to_string(),
            "Failed to erase partition p\\u{7}: m\\u{7f}"
        );
        assert_eq!(
            FastbootError::RebootBootloaderFailed { message: "m\u{009b}H".into() }.to_string(),
            "Failed to reboot to bootloader: m\\u{9b}H"
        );
        assert_eq!(
            FastbootError::RebootFastbootFailed { message: "m\x1b[31m\n".into() }.to_string(),
            "Failed to reboot to userspace fastboot: m\\u{1b}[31m\\n"
        );
        assert_eq!(
            FastbootError::GetAllVarsFailed("v\x1b[31m".into()).to_string(),
            "Failed to get all variables: v\\u{1b}[31m"
        );

        let stream_err = FlashError::StreamFailed {
            command: Command::Oem("cmd\x1b[31m".into()),
            message: "msg\n".into(),
        };
        assert_eq!(stream_err.to_string(), "Stream command 'OEM cmd\\u{1b}[31m' failed: msg\\n");

        let wrapped = FlashError::Error(anyhow::anyhow!("reply\x1b[2J\nforged"));
        assert_eq!(wrapped.to_string(), "reply\\u{1b}[2J\\nforged");
        assert!(
            std::error::Error::source(&wrapped).is_none(),
            "FlashError::Error must not expose unescaped inner source"
        );

        let inner_fb = fastboot::FastbootError::from(fastboot::DownloadError::UnexpectedReply {
            reply: fastboot::reply::Reply::Fail("err\x1b[31m\nforged".into()),
        });
        let fb_err = FastbootError::from(inner_fb);
        let fb_rendered = fb_err.to_string();
        assert!(
            !fb_rendered.chars().any(char::is_control),
            "unexpected control char in FastbootError::Fastboot: {fb_rendered:?}"
        );
        assert!(fb_rendered.contains("err\\u{1b}[31m\\nforged"));
        assert!(
            std::error::Error::source(&fb_err).is_none(),
            "FastbootError::Fastboot must not expose unescaped inner source"
        );

        // TimeoutError carries host-authored multi-line guidance and preserves newlines.
        let timeout = FlashError::TimeoutError("line1\nline2".into());
        assert_eq!(timeout.to_string(), "line1\nline2");
    }
}
