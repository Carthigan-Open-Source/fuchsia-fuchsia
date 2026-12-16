// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fastboot_interface::{
    Fastboot, FastbootError, FastbootInterface, FlashError, RebootEvent, StageError,
    UploadProgress, Variable,
};
use crate::interface_factory::{InterfaceFactory, InterfaceFactoryError};
use crate::stream::{StreamCommand, StreamOp};
use anyhow::{Result, anyhow};
use chrono::Duration;
use fastboot::UploadError::*;
use fastboot::command::{ClientVariable, Command};
use fastboot::reply::Reply;
use fastboot::{
    BUFFER_SIZE, DEFAULT_READ_TIMEOUT, FastbootContext, UploadProgressListener, download,
    read_and_log_info_with_timeout, send, send_with_listener, send_with_timeout, upload,
    upload_from_reader, upload_with_read_timeout,
};
use ffx_futures::BoxFuture;
use futures::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use safe_string::TermSafe;
use std::fmt::Debug;
use std::fs::File;
use std::time::Duration as StdDuration;
use tokio::sync::mpsc::Sender;

/// Total reconnect budget after `reboot-fastboot`. Recovery must boot and switch its USB function
/// before userspace fastboot enumerates, which takes longer than a bootloader reboot and can
/// exceed a factory's single rediscovery or retry window.
const REBOOT_FASTBOOT_RECONNECT_TIMEOUT: StdDuration = StdDuration::from_secs(180);

/// Sleep interval between reconnect attempts after `reboot-fastboot`.
const REBOOT_FASTBOOT_RECONNECT_RETRY_DELAY: StdDuration = StdDuration::from_secs(1);

///////////////////////////////////////////////////////////////////////////////
// FastbootProxy
//

#[derive(Debug)]
pub struct FastbootProxy<T: AsyncRead + AsyncWrite + Unpin + Send, F: InterfaceFactory<T>> {
    interface: Option<T>,
    interface_factory: F,
    ctx: FastbootContext,
    gbl_async_tasks_override: Option<bool>,
}

fn handle_timeout_as_okay(
    r: Result<Reply, fastboot::FastbootError>,
) -> Result<Reply, fastboot::FastbootError> {
    match r {
        Err(fastboot::FastbootError::Read(fastboot::ReadError::Timeout)) => {
            log::debug!("Timed out waiting for bootloader response; assuming it's okay");
            Ok(Reply::Okay("".to_string()))
        }
        _ => r,
    }
}

impl<T, F> FastbootInterface for FastbootProxy<T, F>
where
    T: AsyncRead + AsyncWrite + Unpin + Debug + Send + 'static,
    F: InterfaceFactory<T> + 'static,
{
}

#[derive(Debug)]
struct VariableListener(Sender<Variable>);

impl VariableListener {
    fn new(listener: Sender<Variable>) -> Self {
        Self(listener)
    }
}

impl fastboot::InfoListener for VariableListener {
    async fn on_info(&self, info: String) -> Result<(), fastboot::ReadError> {
        if let Some((name, val)) = info.split_once(':') {
            log::debug!("Got a variable string: {:?}", info);
            self.0
                .send(Variable { name: name.to_string(), value: val.to_string() })
                .await
                .map_err(|e| {
                    fastboot::ReadError::Io(std::io::Error::new(std::io::ErrorKind::Other, e))
                })?;
        } else {
            log::warn!("Expected to get a variable string. Got: {:?}", info);
        }
        Ok(())
    }
}

#[derive(Debug)]
struct ProgressListener<'a>(&'a Sender<UploadProgress>);

impl<'a> ProgressListener<'a> {
    fn new(listener: &'a Sender<UploadProgress>) -> Self {
        Self(listener)
    }
}

impl fastboot::UploadProgressListener for ProgressListener<'_> {
    async fn on_started(&self, size: usize) -> Result<(), fastboot::UploadError> {
        let size = size.try_into().map_err(|e| {
            fastboot::UploadError::CouldNotVerifyUpload(fastboot::ReadError::Io(
                std::io::Error::new(std::io::ErrorKind::InvalidData, e),
            ))
        })?;
        self.0.send(UploadProgress::OnStarted { size }).await.map_err(|e| {
            fastboot::UploadError::CouldNotWriteToInterface(std::io::Error::new(
                std::io::ErrorKind::Other,
                e,
            ))
        })?;
        Ok(())
    }
    async fn on_progress(&self, bytes_written: u64) -> Result<(), fastboot::UploadError> {
        self.0.send(UploadProgress::OnProgress { bytes_written }).await.map_err(|e| {
            fastboot::UploadError::CouldNotWriteToInterface(std::io::Error::new(
                std::io::ErrorKind::Other,
                e,
            ))
        })?;
        Ok(())
    }
    async fn on_error(&self, error: &fastboot::UploadError) -> Result<(), fastboot::UploadError> {
        let escaped = TermSafe::from_str_escaped(error.to_string()).into_inner();
        self.0.send(UploadProgress::OnError { error: anyhow!(escaped) }).await.map_err(|e| {
            fastboot::UploadError::CouldNotWriteToInterface(std::io::Error::new(
                std::io::ErrorKind::Other,
                e,
            ))
        })?;
        Ok(())
    }
    async fn on_finished(&self) -> Result<(), fastboot::UploadError> {
        self.0.send(UploadProgress::OnFinished).await.map_err(|e| {
            fastboot::UploadError::CouldNotWriteToInterface(std::io::Error::new(
                std::io::ErrorKind::Other,
                e,
            ))
        })?;
        Ok(())
    }
}

impl<T, F> FastbootProxy<T, F>
where
    T: AsyncRead + AsyncWrite + Unpin + Debug + Send,
    F: InterfaceFactory<T>,
{
    pub fn new(_target_id: String, interface: T, interface_factory: F) -> Self {
        Self {
            interface: Some(interface),
            interface_factory,
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        }
    }

    #[must_use]
    pub fn with_gbl_async_tasks_override(mut self, enabled: Option<bool>) -> Self {
        self.gbl_async_tasks_override = enabled;
        self
    }

    async fn reconnect(&mut self) -> Result<(), crate::interface_factory::InterfaceFactoryError> {
        // Explicitly here.
        self.interface = None;

        // Wait for it to show up again
        log::debug!("About to rediscover target");
        self.interface_factory.rediscover().await?;

        //Reconnect
        self.interface.replace(self.interface_factory.open().await?);
        log::warn!("Reconnected");
        Ok(())
    }

    async fn reconnect_with_retry(
        &mut self,
        timeout: StdDuration,
        retry_delay: StdDuration,
    ) -> Result<(), InterfaceFactoryError> {
        let mut last_err = None;
        let retry = async {
            loop {
                match self.reconnect().await {
                    Ok(()) => return,
                    Err(err) => {
                        log::debug!("Reconnect after reboot-fastboot failed ({err}); retrying");
                        last_err = Some(err);
                        tokio::time::sleep(retry_delay).await;
                    }
                }
            }
        };
        match tokio::time::timeout(timeout, retry).await {
            Ok(()) => Ok(()),
            Err(_) => {
                Err(InterfaceFactoryError::ReconnectTimeout { last_error: last_err.map(Box::new) })
            }
        }
    }

    async fn send_reboot_command(
        &mut self,
        command: Command,
        listener: Sender<RebootEvent>,
        map_fail: impl FnOnce(String) -> FastbootError,
    ) -> Result<(), FastbootError> {
        // Note: the target may not successfully send a response when asked to reboot,
        // so let's use a short time-out, and treat a timeout error as a success.
        let res = handle_timeout_as_okay(
            send_with_timeout(
                self.ctx.clone(),
                command.clone(),
                self.interface().await?,
                Duration::seconds(3),
            )
            .await,
        )
        .map_err(FastbootError::from);
        match self.invalidate_on_transport_error(res)? {
            Reply::Okay(_) => {
                log::debug!("Successfully sent {command}");
                let send_res = listener.send(RebootEvent::OnReboot).await;
                if send_res.is_err() {
                    log::debug!(
                        "{command} hit error sending the reboot event to caller: {send_res:#?}"
                    );
                }
                Ok(())
            }
            Reply::Fail(s) => Err(map_fail(s)),
            r => Err(FastbootError::UnexpectedReply {
                method: command.to_string(),
                reply: r.to_string(),
            }),
        }
    }

    fn parse_continue_reply(reply: Reply) -> Result<(), FastbootError> {
        match reply {
            Reply::Okay(_) => {
                log::debug!("Successfully sent continue");
                Ok(())
            }
            Reply::Fail(s) => Err(FastbootError::ContinueBootFailed(s)),
            r => Err(FastbootError::UnexpectedReply {
                method: Command::Continue.to_string(),
                reply: r.to_string(),
            }),
        }
    }

    async fn interface(
        &mut self,
    ) -> Result<&mut T, crate::interface_factory::InterfaceFactoryError> {
        if self.interface.is_none() {
            self.interface.replace(self.interface_factory.open().await?);
        }
        Ok(self.interface.as_mut().expect("interface interface not available"))
    }

    fn invalidate_on_transport_error<R>(
        &mut self,
        res: Result<R, FastbootError>,
    ) -> Result<R, FastbootError> {
        if let Err(ref err) = res
            && is_proxy_transport_error(err)
        {
            log::warn!("Invalidating cached fastboot interface after transport error: {err}");
            self.interface = None;
        }
        res
    }

    async fn flash_uploaded(
        &mut self,
        partition_name: &str,
        timeout: Duration,
    ) -> Result<(), FastbootError> {
        // Flash the uploaded file
        let command = Command::Flash(partition_name.to_string());
        let send_reply =
            send_with_timeout(self.ctx.clone(), command.clone(), self.interface().await?, timeout)
                .await;
        match send_reply {
            Ok(reply) => match reply {
                Reply::Okay(_) => Ok(()),
                Reply::Fail(s) => Err(FastbootError::FlashError(FlashError::FlashFailed {
                    partition: partition_name.to_string(),
                    message: s,
                })),
                r @ _ => Err(FastbootError::UnexpectedReply {
                    method: command.to_string(),
                    reply: r.to_string(),
                }),
            },
            Err(ref e) => {
                self.interface = None;
                let e: &fastboot::FastbootError = e;
                if let fastboot::FastbootError::Read(fastboot::ReadError::Timeout) = e {
                    let message = format!(
                        "Time out while waiting on a response from the device. \n\
                            The current timeout is {}.  Try increasing the timeout",
                        timeout
                    );
                    Err(FastbootError::FlashError(FlashError::TimeoutError(message)))
                } else {
                    Err(FastbootError::FlashError(FlashError::Error(anyhow::anyhow!(
                        e.to_string()
                    ))))
                }
            }
        }
    }
}

fn is_fastboot_transport_error(err: &fastboot::FastbootError) -> bool {
    match err {
        fastboot::FastbootError::Io(_) => true,
        fastboot::FastbootError::Read(
            fastboot::ReadError::Io(_)
            | fastboot::ReadError::Timeout
            | fastboot::ReadError::Parse(fastboot::reply::ParseReplyError::ReplyTooShort {
                reply_len: 0,
            }),
        ) => true,
        fastboot::FastbootError::Upload(CouldNotWriteToInterface(_) | CouldNotVerifyUpload(_)) => {
            true
        }
        fastboot::FastbootError::Download(
            fastboot::DownloadError::CouldNotReadToInterface(_)
            | fastboot::DownloadError::CouldNotVerifyDownload(_),
        ) => true,
        _ => false,
    }
}

fn is_proxy_transport_error(err: &FastbootError) -> bool {
    match err {
        FastbootError::Fastboot(e) => is_fastboot_transport_error(e),
        FastbootError::FlashError(FlashError::TimeoutError(_)) => true,
        _ => false,
    }
}

async fn handle_command<T: AsyncRead + AsyncWrite + Unpin>(
    ctx: &FastbootContext,
    cmd: &Command,
    interface: &mut T,
    timeout: Duration,
) -> Result<(), FastbootError> {
    match send_with_timeout(ctx.clone(), cmd.clone(), interface, timeout).await? {
        Reply::Okay(_) => Ok(()),
        Reply::Fail(message) => {
            Err(FlashError::StreamFailed { command: cmd.clone(), message }.into())
        }
        r => Err(FastbootError::UnexpectedReply { method: cmd.to_string(), reply: r.to_string() }),
    }
}

async fn report_upload_err_if_any(
    err: &FastbootError,
    progress_listener: &ProgressListener<'_>,
) -> Result<(), FastbootError> {
    if let FastbootError::Fastboot(fastboot::FastbootError::Upload(upload_err)) = err {
        log::error!("{}", TermSafe::from_str_escaped(upload_err.to_string()));
        progress_listener.on_error(upload_err).await.map_err(fastboot::FastbootError::from)?;
    }
    Ok(())
}

async fn upload_data<T: AsyncRead + AsyncWrite + Unpin>(
    ctx: &FastbootContext,
    data: &[u8],
    interface: &mut T,
    progress_listener: &ProgressListener<'_>,
    reported_bytes: &mut u64,
    timeout: Duration,
    max_ack_timeout: Duration,
) -> Result<(), FastbootError> {
    let expected = data.len().try_into().unwrap();
    let reply =
        send_with_timeout(ctx.clone(), Command::Download(expected), interface, timeout).await?;
    let Reply::Data(received) = reply else {
        return Err(fastboot::FastbootError::from(UnexpectedReply { reply }).into());
    };
    if received != expected {
        return Err(fastboot::FastbootError::from(WrongSizeResponse { received, expected }).into());
    }

    log::trace!("fastboot: starting upload of {} bytes", data.len());
    let mut attempt_written = 0u64;
    // Don't just write_all all the data so that we get incremental progress updates.
    for chunk in data.chunks(BUFFER_SIZE) {
        log::trace!("fastboot: uploading {} bytes", chunk.len());
        if let Err(e) = interface.write_all(chunk).await {
            return Err(fastboot::FastbootError::from(CouldNotWriteToInterface(e)).into());
        }

        attempt_written += u64::try_from(chunk.len()).unwrap();
        if attempt_written > *reported_bytes {
            progress_listener
                .on_progress(attempt_written - *reported_bytes)
                .await
                .map_err(fastboot::FastbootError::from)?;
            *reported_bytes = attempt_written;
        }
    }

    // Keep the full caller timeout on `Command::Download` above (a target may drain background
    // storage work before replying `DATA`), but cap the post-write RAM `OKAY` read so a stalled
    // transfer fails promptly instead of waiting for a long flash-storage timeout.
    let ack_timeout = std::cmp::min(timeout, max_ack_timeout);
    match read_and_log_info_with_timeout(interface, ack_timeout).await {
        Ok(Reply::Okay(_)) => {
            log::trace!("fastboot: uploaded {} bytes", expected);
            Ok(())
        }
        Ok(reply) => Err(fastboot::FastbootError::from(UnexpectedReply { reply }).into()),
        Err(err) => Err(fastboot::FastbootError::from(CouldNotVerifyUpload(err)).into()),
    }
}

impl<T, F> Fastboot for FastbootProxy<T, F>
where
    T: AsyncRead + AsyncWrite + Unpin + Debug + Send,
    F: InterfaceFactory<T>,
{
    fn supports_gbl_async_tasks(&self) -> bool {
        self.gbl_async_tasks_override
            .unwrap_or_else(|| self.interface_factory.supports_gbl_async_tasks())
    }

    fn get_var<'a>(&'a mut self, name: &'a str) -> BoxFuture<'a, Result<String, FastbootError>> {
        Box::pin(async move {
            let command = Command::GetVar(ClientVariable::Oem(name.to_string()));
            let res = match send(self.ctx.clone(), command.clone(), self.interface().await?).await {
                Ok(r) => match r {
                    Reply::Okay(v) => {
                        log::trace!("Got var {}. Content: '{:?}", name, v);
                        Ok(v.trim_end_matches('\0').to_string())
                    }
                    Reply::Fail(message) => {
                        Err(FastbootError::GetVariableError { variable: name.to_string(), message })
                    }
                    r @ _ => Err(FastbootError::UnexpectedReply {
                        method: command.to_string(),
                        reply: r.to_string(),
                    }),
                },
                Err(e) => Err(e.into()),
            };
            self.invalidate_on_transport_error(res)
        })
    }

    fn get_all_vars(
        &mut self,
        listener: Sender<Variable>,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        Box::pin(async move {
            let variable_listener = VariableListener::new(listener);
            let command = Command::GetVar(ClientVariable::All);
            let res = send_with_listener(
                self.ctx.clone(),
                command.clone(),
                self.interface().await?,
                &variable_listener,
            )
            .await
            .map_err(FastbootError::from);
            match self.invalidate_on_transport_error(res)? {
                Reply::Okay(_) => Ok(()),
                Reply::Fail(s) => Err(FastbootError::GetAllVarsFailed(s)),
                r @ _ => Err(FastbootError::UnexpectedReply {
                    method: command.to_string(),
                    reply: r.to_string(),
                }),
            }
        })
    }

    fn flash<'a>(
        &'a mut self,
        partition_name: &'a str,
        path: &'a str,
        listener: Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        Box::pin(async move {
            let file_to_flash = File::open(path).map_err(FlashError::from)?;
            let size = file_to_flash.metadata().map_err(FlashError::from)?.len();
            let size = u32::try_from(size).map_err(|e| FlashError::InvalidFileSize(e))?;
            let progress_listener = ProgressListener::new(&listener);
            let upload_res = upload_with_read_timeout(
                self.ctx.clone(),
                size,
                file_to_flash,
                self.interface().await?,
                &progress_listener,
                timeout,
            )
            .await
            .map_err(FastbootError::from);
            let upload_reply = self.invalidate_on_transport_error(upload_res)?;
            match upload_reply {
                Reply::Okay(s) => log::debug!("Received response from download command: {:?}", s),
                Reply::Fail(s) => {
                    return Err(FastbootError::StageError(StageError::UploadFailed {
                        path: partition_name.to_string(),
                        message: s,
                    }));
                }
                r @ _ => {
                    return Err(FastbootError::UnexpectedReply {
                        method: Command::Download(size).to_string(),
                        reply: r.to_string(),
                    });
                }
            };
            self.flash_uploaded(partition_name, timeout).await
        })
    }

    fn flash_from_reader<'a>(
        &'a mut self,
        partition_name: &'a str,
        size: u32,
        reader: &'a mut (dyn std::io::Read + Send),
        listener: Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        Box::pin(async move {
            let progress_listener = ProgressListener::new(&listener);
            let upload_res = upload_from_reader(
                self.ctx.clone(),
                size,
                reader,
                self.interface().await?,
                &progress_listener,
                timeout,
            )
            .await
            .map_err(FastbootError::from);
            let upload_reply = self.invalidate_on_transport_error(upload_res)?;
            match upload_reply {
                Reply::Okay(s) => log::debug!("Received response from download command: {:?}", s),
                Reply::Fail(s) => {
                    return Err(FastbootError::StageError(StageError::UploadFailed {
                        path: partition_name.to_string(),
                        message: s,
                    }));
                }
                r @ _ => {
                    return Err(FastbootError::UnexpectedReply {
                        method: Command::Download(size).to_string(),
                        reply: r.to_string(),
                    });
                }
            };
            self.flash_uploaded(partition_name, timeout).await
        })
    }

    fn erase<'a>(
        &'a mut self,
        partition_name: &'a str,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        Box::pin(async move {
            let command = Command::Erase(partition_name.to_string());
            let res = send(self.ctx.clone(), command.clone(), self.interface().await?)
                .await
                .map_err(FastbootError::from);
            let reply = self.invalidate_on_transport_error(res)?;
            match reply {
                Reply::Okay(_) => {
                    log::debug!("Successfully erased parition: {}", partition_name);
                    Ok(())
                }
                Reply::Fail(s) => {
                    return Err(FastbootError::ErasePartitionFailed {
                        partition: partition_name.to_string(),
                        message: s,
                    });
                }
                r @ _ => Err(FastbootError::UnexpectedReply {
                    method: command.to_string(),
                    reply: r.to_string(),
                }),
            }
        })
    }

    fn boot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>> {
        Box::pin(async move {
            // Note: the target may not successfully send a response when asked to boot,
            // so let's use a short time-out, and treat a timeout error as a success.
            let reply = handle_timeout_as_okay(
                send_with_timeout(
                    self.ctx.clone(),
                    Command::Boot,
                    self.interface().await?,
                    Duration::seconds(3),
                )
                .await,
            )?;
            match reply {
                Reply::Okay(_) => {
                    log::debug!("Successfully sent boot");
                    Ok(())
                }

                Reply::Fail(s) => return Err(FastbootError::BootFailed(s)),
                r @ _ => Err(FastbootError::UnexpectedReply {
                    method: Command::Reboot.to_string(),
                    reply: r.to_string(),
                }),
            }
        })
    }

    fn reboot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>> {
        Box::pin(async move {
            // Note: the target may not successfully send a response when asked to reboot,
            // so let's use a short time-out, and treat a timeout error as a success.
            let reply = handle_timeout_as_okay(
                send_with_timeout(
                    self.ctx.clone(),
                    Command::Reboot,
                    self.interface().await?,
                    Duration::seconds(3),
                )
                .await,
            )?;
            match reply {
                Reply::Okay(_) => {
                    log::debug!("Successfully sent reboot");
                    Ok(())
                }
                Reply::Fail(s) => return Err(FastbootError::RebootFailed(s)),
                r @ _ => Err(FastbootError::UnexpectedReply {
                    method: Command::Reboot.to_string(),
                    reply: r.to_string(),
                }),
            }
        })
    }

    fn reboot_bootloader(
        &mut self,
        listener: Sender<RebootEvent>,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        Box::pin(async move {
            self.send_reboot_command(Command::RebootBootLoader, listener, |message| {
                FastbootError::RebootBootloaderFailed { message }
            })
            .await?;
            // Once the target is rebooted, reconnect
            self.reconnect().await?;
            Ok(())
        })
    }

    fn reboot_fastboot(
        &mut self,
        listener: Sender<RebootEvent>,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        Box::pin(async move {
            self.send_reboot_command(Command::RebootFastboot, listener, |message| {
                FastbootError::RebootFastbootFailed { message }
            })
            .await?;
            self.reconnect_with_retry(
                REBOOT_FASTBOOT_RECONNECT_TIMEOUT,
                REBOOT_FASTBOOT_RECONNECT_RETRY_DELAY,
            )
            .await?;
            Ok(())
        })
    }

    fn continue_boot(&mut self) -> BoxFuture<'_, Result<(), FastbootError>> {
        Box::pin(async move {
            // Note: the target may not successfully send a response when asked to continue,
            // so let's use a short time-out, and treat a timeout error as a success.
            let reply = handle_timeout_as_okay(
                send_with_timeout(
                    self.ctx.clone(),
                    Command::Continue,
                    self.interface().await?,
                    Duration::seconds(3),
                )
                .await,
            )?;
            Self::parse_continue_reply(reply)
        })
    }

    fn continue_boot_and_wait(
        &mut self,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<(), FastbootError>> {
        Box::pin(async move {
            let res = send_with_timeout(
                self.ctx.clone(),
                Command::Continue,
                self.interface().await?,
                timeout.max(Duration::zero()),
            )
            .await
            .map_err(FastbootError::from);
            // Drop the cached transport on timeout or I/O failure so a late reply cannot desync
            // subsequent commands on the same proxy.
            let reply = self.invalidate_on_transport_error(res)?;
            Self::parse_continue_reply(reply)
        })
    }

    fn get_staged<'a>(&'a mut self, path: &'a str) -> BoxFuture<'a, Result<(), FastbootError>> {
        Box::pin(async move {
            let res = download(self.ctx.clone(), &path.to_string(), self.interface().await?)
                .await
                .map_err(FastbootError::from);
            match self.invalidate_on_transport_error(res)? {
                Reply::Okay(_) => {
                    log::debug!("Successfully downloaded to \"{}\"", path);
                    Ok(())
                }
                Reply::Fail(message) => {
                    return Err(FastbootError::DownloadFailed { path: path.to_string(), message });
                }
                r @ _ => Err(FastbootError::UnexpectedReply {
                    method: Command::Upload.to_string(),
                    reply: r.to_string(),
                }),
            }
        })
    }

    fn stage<'a>(
        &'a mut self,
        path: &'a str,
        listener: Sender<UploadProgress>,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        Box::pin(async move {
            let progress_listener = ProgressListener::new(&listener);
            let file_to_stage = File::open(path).map_err(StageError::from)?;
            let size = file_to_stage.metadata().map_err(StageError::from)?.len();
            let size = u32::try_from(size).map_err(|e| StageError::InvalidFileSize(e))?;
            log::debug!("uploading file size: {}", size);
            let res = upload(
                self.ctx.clone(),
                size,
                file_to_stage,
                self.interface().await?,
                &progress_listener,
            )
            .await
            .map_err(FastbootError::from);
            match self.invalidate_on_transport_error(res)? {
                Reply::Okay(s) => {
                    log::debug!("Received response from download command: {:?}", s);
                    Ok(())
                }
                Reply::Fail(s) => {
                    return Err(FastbootError::StageError(StageError::UploadFailed {
                        path: path.to_string(),
                        message: s,
                    }));
                }
                r @ _ => Err(FastbootError::UnexpectedReply {
                    method: Command::Download(size).to_string(),
                    reply: r.to_string(),
                }),
            }
        })
    }

    fn set_active<'a>(&'a mut self, slot: &'a str) -> BoxFuture<'a, Result<(), FastbootError>> {
        Box::pin(async move {
            // Note: the target may not successfully send a response when asked to set active,
            // so let's use a short time-out, and treat a timeout error as a success.
            // See b/405436515 for more information.
            let command = Command::SetActive(slot.to_string());
            let reply = handle_timeout_as_okay(
                send_with_timeout(
                    self.ctx.clone(),
                    command.clone(),
                    self.interface().await?,
                    Duration::seconds(3),
                )
                .await,
            )?;
            match reply {
                Reply::Okay(_) => {
                    log::debug!("Successfully sent set_active");
                    Ok(())
                }
                Reply::Fail(message) => {
                    return Err(FastbootError::SetActiveFailed { slot: slot.to_string(), message });
                }
                r @ _ => Err(FastbootError::UnexpectedReply {
                    method: command.to_string(),
                    reply: r.to_string(),
                }),
            }
        })
    }

    fn oem<'a>(&'a mut self, command: &'a str) -> BoxFuture<'a, Result<(), FastbootError>> {
        Box::pin(async move {
            let command = Command::Oem(command.to_string());
            let res = send(self.ctx.clone(), command.clone(), self.interface().await?)
                .await
                .map_err(FastbootError::from);
            match self.invalidate_on_transport_error(res)? {
                Reply::Okay(_) => {
                    log::debug!("Successfully sent oem command \"{}\"", command);
                    Ok(())
                }
                Reply::Fail(message) => {
                    return Err(FastbootError::OemCommandFailed {
                        command: command.to_string(),
                        message,
                    });
                }
                r @ _ => Err(FastbootError::UnexpectedReply {
                    method: command.to_string(),
                    reply: r.to_string(),
                }),
            }
        })
    }

    fn oem_with_timeout<'a>(
        &'a mut self,
        command: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        Box::pin(async move {
            let command = Command::Oem(command.to_string());
            let timeout = timeout.max(Duration::zero());
            let res = send_with_timeout(
                self.ctx.clone(),
                command.clone(),
                self.interface().await?,
                timeout,
            )
            .await
            .map_err(FastbootError::from);
            match self.invalidate_on_transport_error(res)? {
                Reply::Okay(_) => {
                    log::debug!("Successfully sent oem command \"{}\"", command);
                    Ok(())
                }
                Reply::Fail(message) => {
                    Err(FastbootError::OemCommandFailed { command: command.to_string(), message })
                }
                r @ _ => Err(FastbootError::UnexpectedReply {
                    method: command.to_string(),
                    reply: r.to_string(),
                }),
            }
        })
    }

    fn stream<'a>(
        &'a mut self,
        name: &'a str,
        stream_command: StreamCommand,
        listener: &'a Sender<UploadProgress>,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<(), FastbootError>> {
        Box::pin(async move {
            let progress_listener = ProgressListener::new(listener);
            let StreamCommand { offset_bytes, op } = stream_command;
            let ctx = self.ctx.clone();

            let length_bytes = match op {
                StreamOp::Fill { val, length_bytes } => {
                    let length_bytes = length_bytes.get();
                    log::trace!("fastboot: filling {} bytes", length_bytes);
                    let finishing_cmd = Command::StreamFill {
                        partition: name.to_owned(),
                        offset_bytes,
                        length_bytes,
                        val,
                    };
                    for attempt in 0..2 {
                        let interface = self.interface().await?;
                        match handle_command(&ctx, &finishing_cmd, interface, timeout).await {
                            Ok(()) => break,
                            Err(err)
                                if attempt == 0
                                    && self.interface_factory.resets_session_on_reconnect()
                                    && is_proxy_transport_error(&err) =>
                            {
                                log::warn!(
                                    "Transient transport error during stream-fill ({err}); \
                                     reconnecting and retrying once"
                                );
                                self.reconnect().await?;
                            }
                            Err(err) => return self.invalidate_on_transport_error(Err(err)),
                        }
                    }
                    progress_listener
                        .on_progress(length_bytes)
                        .await
                        .map_err(fastboot::FastbootError::from)?;
                    length_bytes
                }
                StreamOp::Flash { data, crc32 } => {
                    let _lock = ctx.lock_transfer().await;
                    let finishing_cmd =
                        Command::StreamFlash { partition: name.to_owned(), offset_bytes, crc32 };
                    let mut reported_bytes = 0u64;
                    for attempt in 0..2 {
                        let interface = self.interface().await?;
                        let attempt_res = async {
                            upload_data(
                                &ctx,
                                &data,
                                interface,
                                &progress_listener,
                                &mut reported_bytes,
                                timeout,
                                DEFAULT_READ_TIMEOUT,
                            )
                            .await?;
                            handle_command(&ctx, &finishing_cmd, interface, timeout).await
                        }
                        .await;
                        match attempt_res {
                            Ok(()) => break,
                            Err(err)
                                if attempt == 0
                                    && self.interface_factory.resets_session_on_reconnect()
                                    && is_proxy_transport_error(&err) =>
                            {
                                log::warn!(
                                    "Transient transport error during stream-flash ({err}); \
                                     reconnecting and retrying once"
                                );
                                if let Err(reconn_err) = self.reconnect().await {
                                    report_upload_err_if_any(&err, &progress_listener).await?;
                                    return Err(reconn_err.into());
                                }
                            }
                            Err(err) => {
                                if is_proxy_transport_error(&err) {
                                    log::warn!(
                                        "Invalidating cached fastboot interface after transport error: {err}"
                                    );
                                    self.interface = None;
                                }
                                report_upload_err_if_any(&err, &progress_listener).await?;
                                return Err(err);
                            }
                        }
                    }
                    data.len_u64().get()
                }
            };

            log::trace!("fastboot: streamed {length_bytes} bytes to {name}");
            Ok(())
        })
    }
}

////////////////////////////////////////////////////////////////////////////////
// tests

#[cfg(test)]
mod test {
    use super::*;
    use crate::interface_factory::{InterfaceFactoryBase, InterfaceFactoryError};
    use crate::stream::NonEmptyBytes;
    use fastboot::test_transport::{ScriptedPendingTransport, TestTransport};
    use pretty_assertions::assert_eq;
    use rand::RngExt as _;
    use rand::rngs::SmallRng;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::num::NonZeroU64;
    use tempfile::{NamedTempFile, TempDir};
    use tokio::sync::mpsc;
    use tokio::sync::mpsc::Receiver;

    #[derive(Default, Debug, Clone)]
    struct TestTransportFactory {}

    impl InterfaceFactoryBase<TestTransport> for TestTransportFactory {
        async fn open(&mut self) -> Result<TestTransport, InterfaceFactoryError> {
            Ok(TestTransport::new())
        }

        async fn close(&self) {}

        async fn rediscover(&mut self) -> Result<(), InterfaceFactoryError> {
            Ok(())
        }
    }

    impl InterfaceFactory<TestTransport> for TestTransportFactory {}

    ///////////////////////////////////////////////////////////////////////////
    //  get_var
    //

    #[fuchsia::test]
    async fn test_get_var() -> Result<()> {
        {
            let mut test_transport = TestTransport::new();
            test_transport.push(Reply::Okay("0.4\0\0".to_string()));
            let mut fastboot_client = FastbootProxy {
                interface: Some(test_transport),
                interface_factory: TestTransportFactory {},
                ctx: FastbootContext::new(),
                gbl_async_tasks_override: None,
            };

            assert_eq!(fastboot_client.get_var(&"version").await?, "0.4");
        }
        {
            let mut test_transport = TestTransport::new();
            test_transport.push(Reply::Fail("variable doesnt exist".to_string()));
            let mut fastboot_client = FastbootProxy {
                interface: Some(test_transport),
                interface_factory: TestTransportFactory {},
                ctx: FastbootContext::new(),
                gbl_async_tasks_override: None,
            };

            assert!(fastboot_client.get_var("version").await.is_err())
        }
        {
            let mut test_transport = TestTransport::new();
            test_transport.push(Reply::Data(1234));
            let mut fastboot_client = FastbootProxy {
                interface: Some(test_transport),
                interface_factory: TestTransportFactory {},
                ctx: FastbootContext::new(),
                gbl_async_tasks_override: None,
            };

            assert!(fastboot_client.get_var("version").await.is_err())
        }
        Ok(())
    }

    ///////////////////////////////////////////////////////////////////////////
    //  get_all_vars
    //

    #[fuchsia::test]
    async fn test_get_all_vars() -> Result<()> {
        let (var_client, mut var_server): (Sender<Variable>, Receiver<Variable>) = mpsc::channel(3);
        let mut test_transport = TestTransport::new();
        test_transport.extend([
            Reply::Info("sis:corona".to_string()),
            Reply::Info("cav:babs".to_string()),
            Reply::Info("name:ianthe".to_string()),
            Reply::Okay("Done".to_string()),
        ]);
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let _ = fastboot_client.get_all_vars(var_client).await?;
        assert_eq!(
            var_server.recv().await,
            Some(Variable { name: "sis".to_string(), value: "corona".to_string() })
        );

        assert_eq!(
            var_server.recv().await,
            Some(Variable { name: "cav".to_string(), value: "babs".to_string() })
        );
        assert_eq!(
            var_server.recv().await,
            Some(Variable { name: "name".to_string(), value: "ianthe".to_string() })
        );
        assert!(var_server.recv().await.is_none());
        Ok(())
    }

    #[fuchsia::test]
    async fn test_get_all_vars_error() -> Result<()> {
        let (var_client, mut var_server): (Sender<Variable>, Receiver<Variable>) = mpsc::channel(2);
        let mut test_transport = TestTransport::new();
        test_transport
            .extend([Reply::Info("alt:kiriona".to_string()), Reply::Fail("Done".to_string())]);
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };
        assert!(fastboot_client.get_all_vars(var_client).await.is_err());
        assert_eq!(
            var_server.recv().await,
            Some(Variable { name: "alt".to_string(), value: "kiriona".to_string() })
        );
        assert!(var_server.recv().await.is_none());
        Ok(())
    }

    ///////////////////////////////////////////////////////////////////////////
    // oem
    //

    #[fuchsia::test]
    async fn test_oem_ok() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Info("info line 1".to_string()));
        test_transport.push(Reply::Okay("done".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.oem("version").await.is_ok());
        Ok(())
    }
    #[fuchsia::test]
    async fn test_oem_fail() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Fail("this command failed".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.oem("version").await.is_err());

        Ok(())
    }
    #[fuchsia::test]
    async fn test_oem_bail_unexpected_response() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Data(1234));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.oem("version").await.is_err());

        Ok(())
    }

    ///////////////////////////////////////////////////////////////////////////
    // erase
    //

    #[fuchsia::test]
    async fn test_erase_ok() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Okay("done".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        fastboot_client.erase("slotA").await?;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_erase_fail() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Fail("could not erase".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.erase("slotB").await.is_err());

        Ok(())
    }
    #[fuchsia::test]
    async fn test_erase_bail_unexpected_response() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Data(1234));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.erase("slotC").await.is_err());

        Ok(())
    }

    ///////////////////////////////////////////////////////////////////////////
    // boot
    //

    #[fuchsia::test]
    async fn test_boot_ok() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Okay("done".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        fastboot_client.boot().await?;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_boot_fail() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Fail("could not boot".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.boot().await.is_err());

        Ok(())
    }

    #[fuchsia::test]
    async fn test_boot_unexpected_response() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Data(1234));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.boot().await.is_err());

        Ok(())
    }

    ///////////////////////////////////////////////////////////////////////////
    // reboot
    //

    #[fuchsia::test]
    async fn test_reboot_ok() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Okay("done".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        fastboot_client.reboot().await?;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_reboot_fail() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Fail("could not reboot".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.reboot().await.is_err());

        Ok(())
    }
    #[fuchsia::test]
    async fn test_reboot_unexpected_response() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Data(1234));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.reboot().await.is_err());

        Ok(())
    }

    ///////////////////////////////////////////////////////////////////////////
    // reboot_bootloader
    //

    #[fuchsia::test]
    async fn test_reboot_bootloader_ok() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Okay("done".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let (var_client, mut var_server): (Sender<RebootEvent>, Receiver<RebootEvent>) =
            mpsc::channel(3);

        fastboot_client.reboot_bootloader(var_client).await?;

        assert_eq!(var_server.recv().await, Some(RebootEvent::OnReboot));
        Ok(())
    }

    #[fuchsia::test]
    async fn test_reboot_bootloader_fail() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Fail("could not reboot bootloader".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let (var_client, mut var_server): (Sender<RebootEvent>, Receiver<RebootEvent>) =
            mpsc::channel(3);
        assert!(fastboot_client.reboot_bootloader(var_client).await.is_err());

        assert!(var_server.recv().await.is_none());

        Ok(())
    }
    #[fuchsia::test]
    async fn test_reboot_bootloader_unexpected_response() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Data(1234));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let (var_client, mut var_server): (Sender<RebootEvent>, Receiver<RebootEvent>) =
            mpsc::channel(3);
        assert!(fastboot_client.reboot_bootloader(var_client).await.is_err());

        assert!(var_server.recv().await.is_none());

        Ok(())
    }

    ///////////////////////////////////////////////////////////////////////////
    // reboot_fastboot
    //

    #[derive(Debug)]
    struct FlakyReconnectFactory {
        failures_remaining: usize,
        attempts: usize,
    }

    impl InterfaceFactoryBase<TestTransport> for FlakyReconnectFactory {
        async fn open(&mut self) -> Result<TestTransport, InterfaceFactoryError> {
            Ok(TestTransport::new())
        }

        async fn close(&self) {}

        async fn rediscover(&mut self) -> Result<(), InterfaceFactoryError> {
            self.attempts += 1;
            if self.failures_remaining > 0 {
                self.failures_remaining -= 1;
                return Err(InterfaceFactoryError::RediscoverTargetError(
                    "recovery still booting".to_string(),
                ));
            }
            Ok(())
        }
    }

    impl InterfaceFactory<TestTransport> for FlakyReconnectFactory {}

    #[derive(Debug)]
    struct PendingReconnectFactory;

    impl InterfaceFactoryBase<TestTransport> for PendingReconnectFactory {
        async fn open(&mut self) -> Result<TestTransport, InterfaceFactoryError> {
            Ok(TestTransport::new())
        }

        async fn close(&self) {}

        async fn rediscover(&mut self) -> Result<(), InterfaceFactoryError> {
            futures::future::pending().await
        }
    }

    impl InterfaceFactory<TestTransport> for PendingReconnectFactory {}

    #[fuchsia::test]
    async fn test_reboot_fastboot_ok() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Okay("done".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let (var_client, mut var_server): (Sender<RebootEvent>, Receiver<RebootEvent>) =
            mpsc::channel(3);

        fastboot_client.reboot_fastboot(var_client).await?;

        assert_eq!(var_server.recv().await, Some(RebootEvent::OnReboot));
        Ok(())
    }

    #[fuchsia::test]
    async fn test_reboot_fastboot_fail() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Fail("could not reboot fastboot".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let (var_client, mut var_server): (Sender<RebootEvent>, Receiver<RebootEvent>) =
            mpsc::channel(3);
        let err = fastboot_client.reboot_fastboot(var_client).await.unwrap_err();
        assert!(matches!(
            err,
            FastbootError::RebootFastbootFailed { ref message }
                if message == "could not reboot fastboot"
        ));

        assert!(var_server.recv().await.is_none());

        Ok(())
    }

    #[fuchsia::test]
    async fn test_reboot_fastboot_unexpected_response() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Data(1234));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let (var_client, mut var_server): (Sender<RebootEvent>, Receiver<RebootEvent>) =
            mpsc::channel(3);
        assert!(matches!(
            fastboot_client.reboot_fastboot(var_client).await,
            Err(FastbootError::UnexpectedReply { ref method, .. })
                if method == "REBOOT_FASTBOOT"
        ));

        assert!(var_server.recv().await.is_none());

        Ok(())
    }

    #[fuchsia::test]
    async fn test_reboot_fastboot_transport_error_invalidates_interface() -> Result<()> {
        // Empty transport yields EOF (`ReplyTooShort { reply_len: 0 }`).
        let mut fastboot_client = FastbootProxy {
            interface: Some(TestTransport::new()),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let (var_client, mut var_server): (Sender<RebootEvent>, Receiver<RebootEvent>) =
            mpsc::channel(3);
        assert!(fastboot_client.reboot_fastboot(var_client).await.is_err());
        assert!(
            fastboot_client.interface.is_none(),
            "non-timeout transport error during reboot_fastboot must invalidate cached interface"
        );
        assert!(var_server.recv().await.is_none());
        Ok(())
    }

    #[fuchsia::test]
    async fn test_reboot_fastboot_retries_reconnect() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Okay("done".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: FlakyReconnectFactory { failures_remaining: 1, attempts: 0 },
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let (var_client, mut var_server): (Sender<RebootEvent>, Receiver<RebootEvent>) =
            mpsc::channel(3);
        fastboot_client.reboot_fastboot(var_client).await?;

        assert_eq!(var_server.recv().await, Some(RebootEvent::OnReboot));
        assert_eq!(fastboot_client.interface_factory.attempts, 2);
        Ok(())
    }

    #[fuchsia::test]
    async fn test_reconnect_with_retry_times_out() -> Result<()> {
        let mut fastboot_client = FastbootProxy {
            interface: Some(TestTransport::new()),
            interface_factory: FlakyReconnectFactory {
                failures_remaining: usize::MAX,
                attempts: 0,
            },
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let err = fastboot_client
            .reconnect_with_retry(StdDuration::from_millis(200), StdDuration::from_millis(1))
            .await
            .expect_err("expected reconnect timeout error");
        assert!(matches!(
            err,
            InterfaceFactoryError::ReconnectTimeout { last_error: Some(ref inner) }
                if matches!(
                    inner.as_ref(),
                    InterfaceFactoryError::RediscoverTargetError(msg)
                        if msg == "recovery still booting"
                )
        ));
        let msg = err.to_string();
        assert!(msg.contains("Timed out reconnecting after reboot-fastboot"), "got: {msg}");
        assert!(msg.contains("recovery still booting"), "got: {msg}");
        assert!(fastboot_client.interface_factory.attempts >= 2);
        Ok(())
    }

    #[fuchsia::test]
    async fn test_reconnect_with_retry_bounds_pending_reconnect() -> Result<()> {
        let mut fastboot_client = FastbootProxy {
            interface: Some(TestTransport::new()),
            interface_factory: PendingReconnectFactory,
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let res = tokio::time::timeout(
            StdDuration::from_secs(2),
            fastboot_client
                .reconnect_with_retry(StdDuration::from_millis(50), StdDuration::from_millis(1)),
        )
        .await
        .expect("reconnect_with_retry did not enforce timeout");
        let err = res.expect_err("expected reconnect timeout error");
        assert!(matches!(err, InterfaceFactoryError::ReconnectTimeout { last_error: None }));
        assert_eq!(err.to_string(), "Timed out reconnecting after reboot-fastboot");
        Ok(())
    }

    ///////////////////////////////////////////////////////////////////////////
    // continue_boot
    //

    #[fuchsia::test]
    async fn test_continue_boot_ok() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Okay("done".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        fastboot_client.continue_boot().await?;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_continue_boot_fail() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Fail("could not continue boot".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.continue_boot().await.is_err());

        Ok(())
    }
    #[fuchsia::test]
    async fn test_continue_boot_unexpected_response() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Data(1234));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.continue_boot().await.is_err());

        Ok(())
    }

    #[derive(Debug)]
    struct PendingReadTransport;

    impl AsyncRead for PendingReadTransport {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut [u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Pending
        }
    }

    impl AsyncWrite for PendingReadTransport {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[fuchsia::test]
    async fn test_continue_boot_and_wait_ok_and_fail() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.extend([
            Reply::Okay("".to_string()),
            Reply::Fail("Background sync failed".to_string()),
        ]);
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        fastboot_client.continue_boot_and_wait(Duration::seconds(120)).await?;
        let err = fastboot_client
            .continue_boot_and_wait(Duration::seconds(120))
            .await
            .expect_err("expected Fail reply error");
        assert!(matches!(
            err,
            FastbootError::ContinueBootFailed(ref msg) if msg == "Background sync failed"
        ));
        Ok(())
    }

    #[fuchsia::test]
    async fn test_continue_boot_and_wait_returns_timeout_error() -> Result<()> {
        let mut fastboot_client = FastbootProxy {
            interface: Some(PendingReadTransport),
            interface_factory: QueueTransportFactory::<PendingReadTransport>::new([]),
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let err = fastboot_client
            .continue_boot_and_wait(Duration::milliseconds(20))
            .await
            .expect_err("timeout must return Err instead of Ok");
        assert!(matches!(
            err,
            FastbootError::Fastboot(fastboot::FastbootError::Read(fastboot::ReadError::Timeout))
        ));
        assert!(
            fastboot_client.interface.is_none(),
            "read timeout must invalidate cached interface"
        );
        Ok(())
    }

    ///////////////////////////////////////////////////////////////////////////
    // set_active
    //

    #[fuchsia::test]
    async fn test_set_active_ok() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Okay("done".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        fastboot_client.set_active("slotA").await?;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_set_active_fail() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Fail("could not set active".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.set_active("slotB").await.is_err());

        Ok(())
    }
    #[fuchsia::test]
    async fn test_set_active_bail_unexpected_response() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Data(1234));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.set_active("slotC").await.is_err());

        Ok(())
    }

    ///////////////////////////////////////////////////////////////////////////
    // get_staged
    //

    #[fuchsia::test]
    async fn test_get_staged_ok() -> Result<()> {
        let tmpdir = TempDir::new().unwrap();

        // Generate temporary file
        let (mut file, temp_path) = NamedTempFile::new_in(&tmpdir).unwrap().into_parts();

        let mut test_transport = TestTransport::new();
        test_transport.extend([
            Reply::Data(12),                 // Upload Response (size)
            Reply::Data(1234),               // Upload Response
            Reply::Okay("Done".to_string()), // Upload Done
        ]);

        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        fastboot_client.get_staged(temp_path.to_str().unwrap()).await?;

        let mut buf = Vec::<u8>::new();
        file.read_to_end(&mut buf)?;
        assert_eq!(buf, "DATA000004D2".as_bytes());

        Ok(())
    }

    #[fuchsia::test]
    async fn test_get_staged_fail() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Fail("could not get staged".to_string()));
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.get_staged("slotB").await.is_err());

        Ok(())
    }

    ///////////////////////////////////////////////////////////////////////////
    // stage
    //

    #[fuchsia::test]
    async fn test_stage_ok() -> Result<()> {
        let tmpdir = TempDir::new().unwrap();
        // Generate a large temporary file
        let (mut file, temp_path) = NamedTempFile::new_in(&tmpdir).unwrap().into_parts();
        let mut rng: SmallRng = rand::make_rng();
        let mut buf = Vec::<u8>::new();
        buf.resize(1 * 4096, 0);
        rng.fill(&mut buf[..]);
        file.write_all(&buf).unwrap();
        file.flush().unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut test_transport = TestTransport::new();
        test_transport.extend([
            Reply::Data(4096),               // Download Response
            Reply::Okay("done".to_string()), // Download Okay
        ]);
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let (var_client, mut var_server): (Sender<UploadProgress>, Receiver<UploadProgress>) =
            mpsc::channel(3);

        fastboot_client.stage(temp_path.to_str().unwrap(), var_client).await?;

        assert!(matches!(var_server.recv().await, Some(UploadProgress::OnStarted { size: 4096 })));
        assert!(matches!(
            var_server.recv().await,
            Some(UploadProgress::OnProgress { bytes_written: 4096 })
        ));
        assert!(matches!(var_server.recv().await, Some(UploadProgress::OnFinished)));
        assert!(var_server.recv().await.is_none());

        Ok(())
    }

    #[fuchsia::test]
    async fn test_stage_fail() -> Result<()> {
        let tmpdir = TempDir::new().unwrap();

        // Generate a large temporary file
        let (mut file, temp_path) = NamedTempFile::new_in(&tmpdir).unwrap().into_parts();
        let mut rng: SmallRng = rand::make_rng();
        let mut buf = Vec::<u8>::new();
        buf.resize(1 * 4096, 0);
        rng.fill(&mut buf[..]);
        file.write_all(&buf).unwrap();
        file.flush().unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();

        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Fail("could not stage".to_string()));

        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let (var_client, mut var_server): (Sender<UploadProgress>, Receiver<UploadProgress>) =
            mpsc::channel(2);

        assert!(fastboot_client.stage(temp_path.to_str().unwrap(), var_client).await.is_err());

        assert!(var_server.recv().await.is_none());
        Ok(())
    }

    ///////////////////////////////////////////////////////////////////////////
    // flash
    //

    #[fuchsia::test]
    async fn test_flash_ok() -> Result<()> {
        let tmpdir = TempDir::new().unwrap();

        // Generate a large temporary file
        let (mut file, temp_path) = NamedTempFile::new_in(&tmpdir).unwrap().into_parts();
        let mut rng: SmallRng = rand::make_rng();
        let mut buf = Vec::<u8>::new();
        buf.resize(1 * 4096, 0);
        rng.fill(&mut buf[..]);
        file.write_all(&buf).unwrap();
        file.flush().unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();

        let mut test_transport = TestTransport::new();
        test_transport.extend([
            Reply::Data(4096),           // Download
            Reply::Okay("".to_string()), // Download Ok
            Reply::Okay("".to_string()), // Flash Ok
        ]);

        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let (var_client, mut var_server): (Sender<UploadProgress>, Receiver<UploadProgress>) =
            mpsc::channel(3);

        fastboot_client
            .flash("partition1", temp_path.to_str().unwrap(), var_client, Duration::seconds(1))
            .await?;

        assert!(matches!(var_server.recv().await, Some(UploadProgress::OnStarted { size: 4096 })));
        assert!(matches!(
            var_server.recv().await,
            Some(UploadProgress::OnProgress { bytes_written: 4096 })
        ));
        assert!(matches!(var_server.recv().await, Some(UploadProgress::OnFinished)));
        assert!(var_server.recv().await.is_none());
        Ok(())
    }

    #[fuchsia::test]
    async fn test_flash_fail() -> Result<()> {
        let tmpdir = TempDir::new().unwrap();

        // Generate a large temporary file
        let (mut file, temp_path) = NamedTempFile::new_in(&tmpdir).unwrap().into_parts();
        let mut rng: SmallRng = rand::make_rng();
        let mut buf = Vec::<u8>::new();
        buf.resize(1 * 4096, 0);
        rng.fill(&mut buf[..]);
        file.write_all(&buf).unwrap();
        file.flush().unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();

        let mut test_transport = TestTransport::new();
        test_transport.push(Reply::Fail("could not stage".to_string()));

        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let (var_client, mut var_server): (Sender<UploadProgress>, Receiver<UploadProgress>) =
            mpsc::channel(2);

        assert!(
            fastboot_client
                .flash("partition1", temp_path.to_str().unwrap(), var_client, Duration::seconds(1))
                .await
                .is_err()
        );

        assert!(var_server.recv().await.is_none());
        Ok(())
    }

    #[fuchsia::test]
    async fn test_stream_non_empty_okay_replies() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.extend([
            Reply::Data(4),
            Reply::Okay("0.005s".to_string()), // Non-empty download ack
            Reply::Okay("flashed ok".to_string()), // Non-empty stream-flash ack
            Reply::Okay("filled ok".to_string()), // Non-empty stream-fill ack
        ]);

        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let (progress_tx, mut progress_rx) = mpsc::channel(4);

        let flash_cmd = StreamCommand {
            offset_bytes: 0,
            op: StreamOp::Flash {
                data: NonEmptyBytes::new(bytes::Bytes::from_static(&[1, 2, 3, 4])).unwrap(),
                crc32: 0x1234,
            },
        };
        fastboot_client.stream("zircon_a", flash_cmd, &progress_tx, Duration::seconds(1)).await?;

        let fill_cmd = StreamCommand {
            offset_bytes: 4,
            op: StreamOp::Fill { val: 0, length_bytes: NonZeroU64::new(4096).unwrap() },
        };
        fastboot_client.stream("zircon_a", fill_cmd, &progress_tx, Duration::seconds(1)).await?;

        assert_eq!(progress_rx.recv().await, Some(UploadProgress::OnProgress { bytes_written: 4 }));
        assert_eq!(
            progress_rx.recv().await,
            Some(UploadProgress::OnProgress { bytes_written: 4096 })
        );
        Ok(())
    }

    #[fuchsia::test]
    async fn test_stream_upload_acquires_transfer_lock() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport.extend([
            Reply::Data(4),
            Reply::Okay("".to_string()),
            Reply::Okay("".to_string()),
        ]);

        let ctx = FastbootContext::new();
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: ctx.clone(),
            gbl_async_tasks_override: None,
        };

        let guard = ctx.lock_transfer().await;
        let (progress_tx, _progress_rx) = mpsc::channel(2);
        let flash_cmd = StreamCommand {
            offset_bytes: 0,
            op: StreamOp::Flash {
                data: NonEmptyBytes::new(bytes::Bytes::from_static(&[1, 2, 3, 4])).unwrap(),
                crc32: 0x1234,
            },
        };

        let mut stream_fut = Box::pin(fastboot_client.stream(
            "zircon_a",
            flash_cmd,
            &progress_tx,
            Duration::seconds(1),
        ));
        assert!(futures::poll!(&mut stream_fut).is_pending());

        drop(guard);
        stream_fut.await?;
        Ok(())
    }

    #[derive(Debug)]
    struct QueueTransportFactory<T = TestTransport> {
        transports: std::collections::VecDeque<T>,
        rediscover_count: usize,
        open_count: usize,
        resets_session_on_reconnect: bool,
        supports_gbl_async_tasks: bool,
    }

    impl<T> QueueTransportFactory<T> {
        fn new(transports: impl IntoIterator<Item = T>) -> Self {
            Self {
                transports: transports.into_iter().collect(),
                rediscover_count: 0,
                open_count: 0,
                resets_session_on_reconnect: true,
                supports_gbl_async_tasks: false,
            }
        }

        fn with_resets_session_on_reconnect(mut self, resets: bool) -> Self {
            self.resets_session_on_reconnect = resets;
            self
        }

        fn with_supports_gbl_async_tasks(mut self, supported: bool) -> Self {
            self.supports_gbl_async_tasks = supported;
            self
        }
    }

    impl<T> InterfaceFactoryBase<T> for QueueTransportFactory<T>
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + Sync,
    {
        async fn open(&mut self) -> Result<T, InterfaceFactoryError> {
            self.open_count += 1;
            self.transports
                .pop_front()
                .ok_or_else(|| InterfaceFactoryError::InterfaceOpenError(anyhow!("empty queue")))
        }

        async fn close(&self) {}

        async fn rediscover(&mut self) -> Result<(), InterfaceFactoryError> {
            self.rediscover_count += 1;
            Ok(())
        }

        fn supports_gbl_async_tasks(&self) -> bool {
            self.supports_gbl_async_tasks
        }

        fn resets_session_on_reconnect(&self) -> bool {
            self.resets_session_on_reconnect
        }
    }

    impl<T> InterfaceFactory<T> for QueueTransportFactory<T> where
        T: AsyncRead + AsyncWrite + Unpin + Debug + Send + Sync
    {
    }

    #[fuchsia::test]
    async fn test_stream_reconnects_and_retries_once_on_transport_error() -> Result<()> {
        // First transport accepts `Download` and payload bytes (reporting progress), then drops
        // EOF while waiting for the download ACK.
        let mut broken = TestTransport::new();
        broken.push(Reply::Data(8));

        // Second transport completes the retried `StreamFlash` and a subsequent `StreamFill`
        // that also recovers after one EOF.
        let mut recovered_flash = TestTransport::new();
        recovered_flash.extend([
            Reply::Data(8),
            Reply::Okay("".to_string()),
            Reply::Okay("".to_string()),
            // Next command (`StreamFill`) hits EOF on this connection...
        ]);
        let mut recovered_fill = TestTransport::new();
        recovered_fill.push(Reply::Okay("".to_string()));

        let mut fastboot_client = FastbootProxy {
            interface: Some(broken),
            interface_factory: QueueTransportFactory::new([recovered_flash, recovered_fill]),
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        let (progress_tx, mut progress_rx) = mpsc::channel(8);
        let flash_cmd = StreamCommand {
            offset_bytes: 0,
            op: StreamOp::Flash {
                data: NonEmptyBytes::new(bytes::Bytes::from_static(&[1, 2, 3, 4, 5, 6, 7, 8]))
                    .unwrap(),
                crc32: 0x9999,
            },
        };
        fastboot_client.stream("fvm", flash_cmd, &progress_tx, Duration::seconds(1)).await?;

        let fill_cmd = StreamCommand {
            offset_bytes: 8,
            op: StreamOp::Fill { val: 0, length_bytes: NonZeroU64::new(4096).unwrap() },
        };
        fastboot_client.stream("fvm", fill_cmd, &progress_tx, Duration::seconds(1)).await?;
        drop(progress_tx);

        let mut events = vec![];
        while let Some(ev) = progress_rx.recv().await {
            events.push(ev);
        }
        assert_eq!(
            events,
            vec![
                UploadProgress::OnProgress { bytes_written: 8 },
                UploadProgress::OnProgress { bytes_written: 4096 },
            ],
            "retried stream command must not duplicate progress or emit spurious OnError"
        );
        assert_eq!(fastboot_client.interface_factory.rediscover_count, 2);
        assert_eq!(fastboot_client.interface_factory.open_count, 2);
        Ok(())
    }

    #[fuchsia::test]
    async fn test_transport_error_invalidates_cached_interface() -> Result<()> {
        // Empty transport yields EOF (`ReplyTooShort { reply_len: 0 }`).
        let broken = TestTransport::new();
        let mut fresh = TestTransport::new();
        fresh.push(Reply::Okay("0.4".to_string()));

        let mut fastboot_client = FastbootProxy {
            interface: Some(broken),
            interface_factory: QueueTransportFactory::new([fresh]),
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        assert!(fastboot_client.get_var("version").await.is_err());
        assert!(
            fastboot_client.interface.is_none(),
            "transport EOF must invalidate cached interface"
        );
        assert_eq!(fastboot_client.get_var("version").await?, "0.4");
        assert_eq!(fastboot_client.interface_factory.open_count, 1);
        Ok(())
    }

    #[fuchsia::test]
    async fn test_oem_with_timeout() -> Result<()> {
        let mut test_transport = TestTransport::new();
        test_transport
            .extend([Reply::Okay("".to_string()), Reply::Fail("sync failed".to_string())]);
        let mut fastboot_client = FastbootProxy {
            interface: Some(test_transport),
            interface_factory: TestTransportFactory {},
            ctx: FastbootContext::new(),
            gbl_async_tasks_override: None,
        };

        fastboot_client.oem_with_timeout("gbl-sync-tasks", Duration::seconds(120)).await?;
        assert!(matches!(
            fastboot_client.oem_with_timeout("gbl-sync-tasks", Duration::seconds(120)).await,
            Err(FastbootError::OemCommandFailed { .. })
        ));
        Ok(())
    }

    #[derive(Debug, Default)]
    struct WriteTimeoutTransport {
        replies: std::collections::VecDeque<Vec<u8>>,
        writes_before_timeout: usize,
    }

    impl AsyncRead for WriteTimeoutTransport {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut [u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if let Some(reply) = self.replies.pop_front() {
                let n = reply.len().min(buf.len());
                buf[..n].copy_from_slice(&reply[..n]);
                std::task::Poll::Ready(Ok(n))
            } else {
                std::task::Poll::Ready(Ok(0))
            }
        }
    }

    impl AsyncWrite for WriteTimeoutTransport {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.writes_before_timeout > 0 {
                self.writes_before_timeout -= 1;
                std::task::Poll::Ready(Ok(buf.len()))
            } else {
                std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "bulk write timed out",
                )))
            }
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[fuchsia::test]
    async fn test_stream_does_not_reconnect_when_transport_does_not_reset_session() -> Result<()> {
        // 1. StreamOp::Flash hits a bulk write timeout mid-DATA (USB behavior).
        let write_timeout_transport = WriteTimeoutTransport {
            replies: std::collections::VecDeque::from([b"DATA00000008".to_vec()]),
            writes_before_timeout: 1,
        };
        let mut flash_client = FastbootProxy::new(
            "usb-serial".to_string(),
            write_timeout_transport,
            QueueTransportFactory::<WriteTimeoutTransport>::new([])
                .with_resets_session_on_reconnect(false),
        );

        let (progress_tx, mut progress_rx) = mpsc::channel(4);
        let flash_cmd = StreamCommand {
            offset_bytes: 0,
            op: StreamOp::Flash {
                data: NonEmptyBytes::new(bytes::Bytes::from_static(&[1, 2, 3, 4, 5, 6, 7, 8]))
                    .unwrap(),
                crc32: 0x9999,
            },
        };
        let err = flash_client
            .stream("fvm", flash_cmd, &progress_tx, Duration::seconds(1))
            .await
            .expect_err("mid-DATA USB write timeout must fail without reconnecting");
        assert!(matches!(
            err,
            FastbootError::Fastboot(fastboot::FastbootError::Upload(CouldNotWriteToInterface(
                ref io_err
            ))) if io_err.kind() == std::io::ErrorKind::TimedOut
        ));
        assert_eq!(flash_client.interface_factory.rediscover_count, 0);
        assert_eq!(flash_client.interface_factory.open_count, 0);
        assert!(flash_client.interface.is_none());
        assert!(matches!(progress_rx.recv().await, Some(UploadProgress::OnError { .. })));

        // 2. StreamOp::Fill hits transport EOF when `resets_session_on_reconnect` is false.
        let mut fill_client = FastbootProxy::new(
            "usb-serial".to_string(),
            TestTransport::new(),
            QueueTransportFactory::new([]).with_resets_session_on_reconnect(false),
        );
        let fill_cmd = StreamCommand {
            offset_bytes: 0,
            op: StreamOp::Fill { val: 0, length_bytes: NonZeroU64::new(4096).unwrap() },
        };
        assert!(
            fill_client.stream("fvm", fill_cmd, &progress_tx, Duration::seconds(1)).await.is_err()
        );
        assert_eq!(fill_client.interface_factory.rediscover_count, 0);
        assert_eq!(fill_client.interface_factory.open_count, 0);
        assert!(fill_client.interface.is_none());
        Ok(())
    }

    #[fuchsia::test]
    fn test_gbl_async_tasks_override() {
        for factory_default in [false, true] {
            let proxy = FastbootProxy::new(
                "target".to_string(),
                TestTransport::new(),
                QueueTransportFactory::new([]).with_supports_gbl_async_tasks(factory_default),
            );
            assert_eq!(proxy.supports_gbl_async_tasks(), factory_default);
            assert!(!proxy.with_gbl_async_tasks_override(Some(false)).supports_gbl_async_tasks());

            let proxy = FastbootProxy::new(
                "target".to_string(),
                TestTransport::new(),
                QueueTransportFactory::new([]).with_supports_gbl_async_tasks(factory_default),
            );
            assert!(proxy.with_gbl_async_tasks_override(Some(true)).supports_gbl_async_tasks());
        }
    }

    #[fuchsia::test]
    async fn test_upload_data_keeps_caller_timeout_for_download_header_and_caps_okay() -> Result<()>
    {
        let ctx = FastbootContext::new();
        let data = [1u8, 2, 3, 4];
        let caller_timeout = Duration::seconds(600);
        let max_ack_timeout = Duration::milliseconds(50);

        // 1. `DATA` arrives after `max_ack_timeout` (150ms > 50ms) while `caller_timeout` is 600s;
        // `Command::Download` must still honor the full caller timeout.
        let (progress_tx, _progress_rx) = mpsc::channel(4);
        let listener = ProgressListener::new(&progress_tx);
        let mut delayed_data = ScriptedPendingTransport::new(
            Some(StdDuration::from_millis(150)),
            [Reply::Data(4), Reply::Okay("".to_string())],
        );
        let mut reported_bytes = 0u64;
        upload_data(
            &ctx,
            &data,
            &mut delayed_data,
            &listener,
            &mut reported_bytes,
            caller_timeout,
            max_ack_timeout,
        )
        .await?;

        // 2. `DATA` and payload writes succeed, then the post-write `OKAY` stalls; `upload_data`
        // must time out at `max_ack_timeout` instead of waiting for `caller_timeout` (600s).
        let mut stalled_okay = ScriptedPendingTransport::new(None, [Reply::Data(4)]);
        let mut reported_bytes = 0u64;
        let res = tokio::time::timeout(
            StdDuration::from_secs(5),
            upload_data(
                &ctx,
                &data,
                &mut stalled_okay,
                &listener,
                &mut reported_bytes,
                caller_timeout,
                max_ack_timeout,
            ),
        )
        .await
        .expect("upload_data did not cap post-write OKAY timeout");
        assert!(matches!(
            res,
            Err(FastbootError::Fastboot(fastboot::FastbootError::Upload(CouldNotVerifyUpload(
                fastboot::ReadError::Timeout
            ))))
        ));
        Ok(())
    }

    #[fuchsia::test]
    async fn test_stream_upload_honors_short_and_non_positive_okay_timeout() -> Result<()> {
        for timeout in [Duration::milliseconds(50), Duration::zero(), Duration::seconds(-5)] {
            let transport = ScriptedPendingTransport::new(None, [Reply::Data(4)]);
            let mut client = FastbootProxy::new(
                "usb-serial".to_string(),
                transport,
                QueueTransportFactory::<ScriptedPendingTransport>::new([])
                    .with_resets_session_on_reconnect(false),
            );
            let (progress_tx, _progress_rx) = mpsc::channel(4);
            let flash_cmd = StreamCommand {
                offset_bytes: 0,
                op: StreamOp::Flash {
                    data: NonEmptyBytes::new(bytes::Bytes::from_static(&[1, 2, 3, 4])).unwrap(),
                    crc32: 0x1234,
                },
            };

            let res = tokio::time::timeout(
                StdDuration::from_secs(5),
                client.stream("zircon_a", flash_cmd, &progress_tx, timeout),
            )
            .await
            .unwrap_or_else(|_| panic!("stream stalled on post-write OKAY for timeout {timeout}"));
            assert!(
                matches!(
                    res,
                    Err(FastbootError::Fastboot(fastboot::FastbootError::Upload(
                        CouldNotVerifyUpload(fastboot::ReadError::Timeout)
                    )))
                ),
                "unexpected result for stream({timeout}): {res:?}"
            );
            assert!(
                client.interface.is_none(),
                "post-write OKAY timeout must invalidate cached interface"
            );
        }
        Ok(())
    }
}
