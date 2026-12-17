// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fdomain_client::HandleBased as _;
use fdomain_client::fidl::Proxy as _;
use fdomain_fuchsia_developer_console as fconsole;
use ffx_target_shell_args::ShellCommand;
use ffx_writer::{SimpleWriter, ToolIO as _};
use fho::{FfxMain, FfxTool};
use fuchsia_sync::Mutex;
use futures::future::Either;
use futures::{AsyncReadExt as _, SinkExt as _, StreamExt as _};
use socket_to_stdio::Stdout;
use std::pin::pin;
use target_holders::toolbox;
use zx_status::Status;

const CONSOLE_PROCESS_NAME: &str = "ffx-target-shell";
const IO_BUFFER_SIZE: usize = 8192;
const STDIN_BUFFER_CHUNKS: usize = 4;
const BROKEN_PIPE_EXIT_CODE: i32 = 141;
const TRANSPORT_LOST_EXIT_CODE: i32 = 255;

#[derive(Debug)]
enum RunError {
    TransportLost(fdomain_client::Error),
    Fho(fho::Error),
}

impl From<fho::Error> for RunError {
    fn from(err: fho::Error) -> Self {
        Self::Fho(err)
    }
}

impl RunError {
    fn into_fho(self, stderr: &mut dyn std::io::Write) -> fho::Error {
        match self {
            Self::TransportLost(err) => {
                let _ = writeln!(stderr, "{err}");
                fho::Error::ExitWithCode(TRANSPORT_LOST_EXIT_CODE)
            }
            Self::Fho(err) => err,
        }
    }
}

#[derive(FfxTool)]
pub struct ShellTool {
    #[command]
    cmd: ShellCommand,
    #[with(toolbox())]
    launcher: fconsole::LauncherProxy,
}

fho::embedded_plugin!(ShellTool);

impl FfxMain for ShellTool {
    type Writer = SimpleWriter;

    type Error = ::fho::Error;

    async fn main(self, mut writer: Self::Writer) -> fho::Result<()> {
        let Self { cmd: ShellCommand { shell_command }, launcher } = self;

        if shell_command.is_empty() {
            // Put the terminal into raw mode before launching the remote console so non-TTY
            // invocation errors fail cleanly without leaving a remote PTY process behind.
            let stdout = Stdout::raw().map_err(|err| fho::user_error!(err))?;
            return run_interactive(
                launcher,
                move |client| async move {
                    socket_to_stdio::connect_fdomain_socket_to_stdio(client, stdout).await.map_err(
                        |err| match fdomain_transport_error_from_chain(err.chain()) {
                            Some(transport_err) => RunError::TransportLost(transport_err.clone()),
                            None => RunError::Fho(fho::bug!(err)),
                        },
                    )
                },
                &mut writer,
            )
            .await;
        }

        run_non_interactive(launcher, shell_command, || std::io::stdin().lock(), &mut writer).await
    }
}

async fn launch_console(
    launcher: &fconsole::LauncherProxy,
    options: fconsole::LaunchOptions,
) -> Result<i64, RunError> {
    match launcher.launch(options).await {
        Ok(Ok(return_code)) => Ok(return_code),
        Ok(Err(err)) => Err(RunError::Fho(fho::bug!("failed to launch console: {err:?}"))),
        Err(err) => match fdomain_transport_error_from_fidl(&err) {
            Some(transport_err) => Err(RunError::TransportLost(transport_err.clone())),
            None => Err(RunError::Fho(fho::bug!(err))),
        },
    }
}

async fn run_interactive<F, Fut>(
    launcher: fconsole::LauncherProxy,
    connect_stdio: F,
    writer: &mut SimpleWriter,
) -> fho::Result<()>
where
    F: FnOnce(fdomain_client::Socket) -> Fut,
    Fut: std::future::Future<Output = Result<(), RunError>>,
{
    let (client, server) = launcher.domain().create_stream_socket();
    // Keep the local eventpair end alive for the lifetime of the launch so disconnecting from
    // the host tears down the remote console job.
    let (local_stopper, stopper) = launcher.domain().create_event_pair();

    let options = fconsole::LaunchOptions {
        name: Some(CONSOLE_PROCESS_NAME.to_string()),
        args: None,
        stopper: Some(stopper),
        io_handles: Some(fconsole::IoHandles::PtySocket(server)),
        ..Default::default()
    };

    let result =
        futures::future::try_join(launch_console(&launcher, options), connect_stdio(client)).await;
    drop(local_stopper);
    result.map(|(_exit_code, ())| ()).map_err(|err| err.into_fho(writer.stderr()))
}

async fn run_non_interactive<R>(
    launcher: fconsole::LauncherProxy,
    shell_command: Vec<String>,
    stdin: impl FnOnce() -> R + Send + 'static,
    writer: &mut SimpleWriter,
) -> fho::Result<()>
where
    R: std::io::Read,
{
    let domain = launcher.domain();
    let (stdin_client, stdin_server) = domain.create_stream_socket();
    let (stdout_client, stdout_server) = domain.create_stream_socket();
    let (stderr_client, stderr_server) = domain.create_stream_socket();
    let (local_stopper, stopper) = domain.create_event_pair();

    let options = fconsole::LaunchOptions {
        name: Some(CONSOLE_PROCESS_NAME.to_string()),
        args: Some(vec![shell_command.join(" ")]),
        stopper: Some(stopper),
        io_handles: Some(fconsole::IoHandles::RawHandles(fconsole::RawHandles {
            stdin: Some(stdin_server.into()),
            stdout: Some(stdout_server.into()),
            stderr: Some(stderr_server.into()),
        })),
        ..Default::default()
    };

    let writer = Mutex::new(writer);
    let result: Result<i64, RunError> = {
        let stdout_fut = copy_socket_to_writer(stdout_client, "stdout", |bytes| {
            let mut guard = writer.lock();
            write_and_flush(&mut **guard, bytes)
        });
        let stderr_fut = copy_socket_to_writer(stderr_client, "stderr", |bytes| {
            let mut guard = writer.lock();
            write_and_flush(guard.stderr(), bytes)
        });

        let launch_fut = launch_console(&launcher, options);
        let outputs_and_launch =
            pin!(futures::future::try_join3(launch_fut, stdout_fut, stderr_fut));
        let stdin_fut = pin!(forward_stdin(stdin_client, stdin));

        match futures::future::select(stdin_fut, outputs_and_launch).await {
            Either::Left((Ok(()), outputs_and_launch)) => {
                outputs_and_launch.await.map(|(exit_code, (), ())| exit_code)
            }
            Either::Left((Err(err), _outputs_and_launch)) => Err(err),
            Either::Right((outputs_res, _stdin_fut)) => {
                outputs_res.map(|(exit_code, (), ())| exit_code)
            }
        }
    };
    drop(local_stopper);
    let exit_code = result.map_err(|err| err.into_fho(writer.into_inner().stderr()))?;
    propagate_exit_code(exit_code)
}

async fn copy_socket_to_writer(
    mut socket: fdomain_client::Socket,
    stream_name: &str,
    mut write_chunk: impl FnMut(&[u8]) -> fho::Result<()>,
) -> Result<(), RunError> {
    let mut buf = vec![0u8; IO_BUFFER_SIZE];
    loop {
        let bytes_read = socket.read(&mut buf).await.map_err(|err| {
            match fdomain_transport_error_from_io(&err) {
                Some(transport_err) => RunError::TransportLost(transport_err.clone()),
                None => RunError::Fho(fho::bug!("reading from target {stream_name}: {err}")),
            }
        })?;
        if bytes_read == 0 {
            return Ok(());
        }
        write_chunk(&buf[..bytes_read])?;
    }
}

fn write_and_flush<W: std::io::Write + ?Sized>(out: &mut W, bytes: &[u8]) -> fho::Result<()> {
    out.write_all(bytes).and_then(|()| out.flush()).map_err(|err| match err.kind() {
        std::io::ErrorKind::BrokenPipe => fho::Error::ExitWithCode(BROKEN_PIPE_EXIT_CODE),
        _ => fho::Error::IoError(err),
    })
}

async fn forward_stdin<R>(
    stdin_client: fdomain_client::Socket,
    stdin: impl FnOnce() -> R + Send + 'static,
) -> Result<(), RunError>
where
    R: std::io::Read,
{
    let (mut stdin_send, mut stdin_recv) =
        futures::channel::mpsc::channel::<Vec<u8>>(STDIN_BUFFER_CHUNKS);
    let _: std::thread::JoinHandle<()> = std::thread::Builder::new()
        .name("ffx-target-shell stdin".into())
        .spawn(move || {
            let mut stdin = stdin();
            let mut buf = vec![0u8; IO_BUFFER_SIZE];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(bytes_read) => {
                        if futures::executor::block_on(stdin_send.send(buf[..bytes_read].to_vec()))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        log::debug!("stdin read ended with error: {err}");
                        break;
                    }
                }
            }
        })
        .map_err(|err| RunError::Fho(fho::bug!("spawning stdin thread: {err}")))?;

    while let Some(chunk) = stdin_recv.next().await {
        if let Err(err) = stdin_client.fdomain_write_all(&chunk).await {
            if is_peer_closed(&err) {
                break;
            }
            if is_transport_error(&err) {
                return Err(RunError::TransportLost(err));
            }
            return Err(RunError::Fho(fho::bug!("writing to target stdin: {err}")));
        }
    }
    drop(stdin_recv);
    let _ = stdin_client.close().await;
    Ok(())
}

fn is_transport_error(err: &fdomain_client::Error) -> bool {
    matches!(err, fdomain_client::Error::Transport(_))
}

fn fdomain_transport_error_from_fidl(err: &fidl::Error) -> Option<&fdomain_client::Error> {
    match err {
        fidl::Error::ClientRead(fidl::TransportError::Other(inner))
        | fidl::Error::ClientWrite(fidl::TransportError::Other(inner)) => {
            inner.downcast_ref::<fdomain_client::Error>().filter(|err| is_transport_error(err))
        }
        _ => None,
    }
}

fn fdomain_transport_error_from_io(err: &std::io::Error) -> Option<&fdomain_client::Error> {
    err.get_ref()
        .and_then(|inner| inner.downcast_ref::<fdomain_client::Error>())
        .filter(|err| is_transport_error(err))
}

fn fdomain_transport_error_from_chain<'a>(
    mut chain: impl Iterator<Item = &'a (dyn std::error::Error + 'static)>,
) -> Option<&'a fdomain_client::Error> {
    chain.find_map(|cause| {
        if let Some(err) = cause.downcast_ref::<fdomain_client::Error>() {
            return is_transport_error(err).then_some(err);
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            return fdomain_transport_error_from_io(io_err);
        }
        None
    })
}

fn is_peer_closed(err: &fdomain_client::Error) -> bool {
    let raw_status = match err {
        fdomain_client::Error::SocketWrite(write_err) => match write_err.error {
            fdomain_client::FDomainError::TargetError(raw) => Some(raw),
            _ => None,
        },
        fdomain_client::Error::FDomain(fdomain_client::FDomainError::TargetError(raw)) => {
            Some(*raw)
        }
        _ => None,
    };
    raw_status.is_some_and(|raw| {
        raw == Status::PEER_CLOSED.into_raw() || raw == Status::BAD_STATE.into_raw()
    })
}

fn propagate_exit_code(return_code: i64) -> fho::Result<()> {
    if return_code == 0 {
        return Ok(());
    }
    // On Unix, std::process::exit preserves only the low 8 bits, so non-zero Zircon return codes
    // whose low byte is zero (such as ZX_TASK_RETCODE_SYSCALL_KILL = -1024) would otherwise wrap
    // to 0.
    let code = i32::try_from(return_code).ok().filter(|code| code & 0xff != 0).unwrap_or(1);
    fho::exit_with_code!(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use ffx_writer::TestBuffers;
    use futures::channel::oneshot;
    use futures::{Future as _, Stream};
    use pretty_assertions::assert_eq;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};

    struct ClosableTransport {
        disconnect: oneshot::Receiver<Option<std::io::Error>>,
    }

    impl fdomain_client::FDomainTransport for ClosableTransport {
        fn poll_send_message(
            self: Pin<&mut Self>,
            _msg: &[u8],
            _ctx: &mut Context<'_>,
        ) -> Poll<Result<(), Option<std::io::Error>>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for ClosableTransport {
        type Item = Result<Box<[u8]>, std::io::Error>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            match Pin::new(&mut self.disconnect).poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Ok(Some(err))) => Poll::Ready(Some(Err(err))),
                Poll::Ready(Ok(None) | Err(_)) => Poll::Ready(None),
            }
        }
    }

    fn new_closable_client() -> (
        Arc<fdomain_client::Client>,
        oneshot::Sender<Option<std::io::Error>>,
        impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let (tx, rx) = oneshot::channel();
        let (client, client_fut) =
            fdomain_client::Client::new(ClosableTransport { disconnect: rx });
        (client, tx, client_fut)
    }

    async fn run_with_transport_drop<F, T>(
        client_fut: impl std::future::Future<Output = ()>,
        disconnect: oneshot::Sender<Option<std::io::Error>>,
        disconnect_error: Option<std::io::Error>,
        test_fut: F,
    ) -> T
    where
        F: std::future::Future<Output = T>,
    {
        let client_fut = pin!(client_fut);
        let test_fut = pin!(test_fut);
        let trigger_and_client = pin!(async move {
            let _ = disconnect.send(disconnect_error);
            client_fut.await;
        });
        match futures::future::select(trigger_and_client, test_fut).await {
            Either::Left(((), test_fut)) => test_fut.await,
            Either::Right((result, _)) => result,
        }
    }

    #[fuchsia::test]
    async fn non_interactive_separates_stdout_and_stderr() {
        let client = fdomain_local::local_client_empty();
        let launcher =
            target_holders::fake_async_proxy::<fconsole::LauncherProxy>(client, async move |req| {
                let fconsole::LauncherRequest::Launch { payload, responder } = req else {
                    panic!("unexpected launcher request: {req:?}");
                };
                assert_eq!(payload.name.as_deref(), Some(CONSOLE_PROCESS_NAME));
                assert_eq!(payload.args, Some(vec!["echo out; echo err >&2".to_string()]));
                assert!(payload.stopper.is_some());
                let Some(fconsole::IoHandles::RawHandles(raw)) = payload.io_handles else {
                    panic!("expected RawHandles");
                };
                let stdout_sock = fdomain_client::Socket::from(raw.stdout.expect("stdout handle"));
                let stderr_sock = fdomain_client::Socket::from(raw.stderr.expect("stderr handle"));
                stdout_sock.fdomain_write_all(b"stdout payload\n").await.unwrap();
                stderr_sock.fdomain_write_all(b"stderr payload\n").await.unwrap();
                stdout_sock.close().await.unwrap();
                stderr_sock.close().await.unwrap();
                responder.send(Ok(0)).unwrap();
            });

        let buffers = TestBuffers::default();
        let mut writer = SimpleWriter::new_test(&buffers);
        run_non_interactive(
            launcher,
            vec!["echo".into(), "out;".into(), "echo".into(), "err".into(), ">&2".into()],
            || &[][..],
            &mut writer,
        )
        .await
        .expect("non-interactive run should succeed");

        let (stdout, stderr) = buffers.into_strings();
        assert_eq!(stdout, "stdout payload\n");
        assert_eq!(stderr, "stderr payload\n");
    }

    #[fuchsia::test]
    async fn non_interactive_binary_stdin_and_eof() {
        let payload_bytes: &'static [u8] = b"\x00\x01\x03\x04\r\n\xff";
        let client = fdomain_local::local_client_empty();
        let launcher =
            target_holders::fake_async_proxy::<fconsole::LauncherProxy>(client, async move |req| {
                let fconsole::LauncherRequest::Launch { payload, responder } = req else {
                    panic!("unexpected launcher request: {req:?}");
                };
                let Some(fconsole::IoHandles::RawHandles(raw)) = payload.io_handles else {
                    panic!("expected RawHandles");
                };
                let mut stdin_sock = fdomain_client::Socket::from(raw.stdin.expect("stdin handle"));
                let stdout_sock = fdomain_client::Socket::from(raw.stdout.expect("stdout handle"));
                let stderr_sock = fdomain_client::Socket::from(raw.stderr.expect("stderr handle"));

                let mut received = Vec::new();
                stdin_sock.read_to_end(&mut received).await.unwrap();
                assert_eq!(received.as_slice(), payload_bytes);

                stdout_sock.fdomain_write_all(&received).await.unwrap();
                stdout_sock.close().await.unwrap();
                stderr_sock.close().await.unwrap();
                responder.send(Ok(0)).unwrap();
            });

        let buffers = TestBuffers::default();
        let mut writer = SimpleWriter::new_test(&buffers);
        run_non_interactive(launcher, vec!["cat".into()], move || payload_bytes, &mut writer)
            .await
            .expect("binary stdin echo should succeed");

        let (stdout, stderr) = buffers.into_stdio();
        assert_eq!(stdout.as_slice(), payload_bytes);
        assert!(stderr.is_empty());
    }

    #[fuchsia::test]
    async fn non_interactive_does_not_block_on_open_stdin() {
        let (unblock_tx, unblock_rx) = std::sync::mpsc::channel::<()>();
        let client = fdomain_local::local_client_empty();
        let launcher =
            target_holders::fake_async_proxy::<fconsole::LauncherProxy>(client, async move |req| {
                let fconsole::LauncherRequest::Launch { payload, responder } = req else {
                    panic!("unexpected launcher request: {req:?}");
                };
                let Some(fconsole::IoHandles::RawHandles(raw)) = payload.io_handles else {
                    panic!("expected RawHandles");
                };
                let stdout_sock = fdomain_client::Socket::from(raw.stdout.expect("stdout handle"));
                let stderr_sock = fdomain_client::Socket::from(raw.stderr.expect("stderr handle"));
                stdout_sock.fdomain_write_all(b"hello\n").await.unwrap();
                stdout_sock.close().await.unwrap();
                stderr_sock.close().await.unwrap();
                responder.send(Ok(0)).unwrap();
            });

        let buffers = TestBuffers::default();
        let mut writer = SimpleWriter::new_test(&buffers);
        run_non_interactive(
            launcher,
            vec!["echo".into(), "hello".into()],
            move || {
                let _ = unblock_rx.recv();
                &[][..]
            },
            &mut writer,
        )
        .await
        .expect("should complete without waiting for open stdin");

        let _ = unblock_tx.send(());
        let (stdout, stderr) = buffers.into_strings();
        assert_eq!(stdout, "hello\n");
        assert!(stderr.is_empty());
    }

    #[fuchsia::test]
    async fn non_interactive_handles_early_target_stdin_close() {
        let client = fdomain_local::local_client_empty();
        let launcher =
            target_holders::fake_async_proxy::<fconsole::LauncherProxy>(client, async move |req| {
                let fconsole::LauncherRequest::Launch { payload, responder } = req else {
                    panic!("unexpected launcher request: {req:?}");
                };
                let Some(fconsole::IoHandles::RawHandles(raw)) = payload.io_handles else {
                    panic!("expected RawHandles");
                };
                let stdin_sock = fdomain_client::Socket::from(raw.stdin.expect("stdin handle"));
                let stdout_sock = fdomain_client::Socket::from(raw.stdout.expect("stdout handle"));
                let stderr_sock = fdomain_client::Socket::from(raw.stderr.expect("stderr handle"));
                stdin_sock.close().await.unwrap();
                stdout_sock.fdomain_write_all(b"ok\n").await.unwrap();
                stdout_sock.close().await.unwrap();
                stderr_sock.close().await.unwrap();
                responder.send(Ok(0)).unwrap();
            });

        let buffers = TestBuffers::default();
        let mut writer = SimpleWriter::new_test(&buffers);
        run_non_interactive(
            launcher,
            vec!["true".into()],
            || &b"ignored stdin payload"[..],
            &mut writer,
        )
        .await
        .expect("early target stdin close should succeed");

        let (stdout, stderr) = buffers.into_strings();
        assert_eq!(stdout, "ok\n");
        assert!(stderr.is_empty());
    }

    #[fuchsia::test]
    async fn forward_stdin_ignores_peer_closed() {
        let client = fdomain_local::local_client_empty();
        let (stdin_client, stdin_server) = client.create_stream_socket();
        stdin_server.close().await.unwrap();

        forward_stdin(stdin_client, || &b"ignored stdin payload"[..])
            .await
            .expect("peer closed on stdin socket should not fail");
    }

    #[fuchsia::test]
    async fn non_interactive_propagates_nonzero_exit_code() {
        let client = fdomain_local::local_client_empty();
        let launcher =
            target_holders::fake_async_proxy::<fconsole::LauncherProxy>(client, async move |req| {
                let fconsole::LauncherRequest::Launch { payload, responder } = req else {
                    panic!("unexpected launcher request: {req:?}");
                };
                let Some(fconsole::IoHandles::RawHandles(raw)) = payload.io_handles else {
                    panic!("expected RawHandles");
                };
                let stdout_sock = fdomain_client::Socket::from(raw.stdout.expect("stdout handle"));
                let stderr_sock = fdomain_client::Socket::from(raw.stderr.expect("stderr handle"));
                stderr_sock.fdomain_write_all(b"fail\n").await.unwrap();
                stdout_sock.close().await.unwrap();
                stderr_sock.close().await.unwrap();
                responder.send(Ok(42)).unwrap();
            });

        let buffers = TestBuffers::default();
        let mut writer = SimpleWriter::new_test(&buffers);
        let result = run_non_interactive(
            launcher,
            vec!["exit".into(), "42".into()],
            || &[][..],
            &mut writer,
        )
        .await;

        assert_matches!(result, Err(fho::Error::ExitWithCode(42)));
        assert_eq!(buffers.into_stderr_str(), "fail\n");
    }

    #[fuchsia::test]
    async fn non_interactive_maps_zero_low_byte_nonzero_return_code_to_one() {
        let client = fdomain_local::local_client_empty();
        let launcher =
            target_holders::fake_async_proxy::<fconsole::LauncherProxy>(client, async move |req| {
                let fconsole::LauncherRequest::Launch { responder, .. } = req else {
                    panic!("unexpected launcher request: {req:?}");
                };
                responder.send(Ok(-1024)).unwrap();
            });

        let buffers = TestBuffers::default();
        let mut writer = SimpleWriter::new_test(&buffers);
        let result =
            run_non_interactive(launcher, vec!["killed".into()], || &[][..], &mut writer).await;

        assert_matches!(result, Err(fho::Error::ExitWithCode(1)));
    }

    #[fuchsia::test]
    async fn non_interactive_surfaces_launcher_error() {
        let client = fdomain_local::local_client_empty();
        let launcher =
            target_holders::fake_async_proxy::<fconsole::LauncherProxy>(client, async move |req| {
                let fconsole::LauncherRequest::Launch { responder, .. } = req else {
                    panic!("unexpected launcher request: {req:?}");
                };
                responder.send(Err(fconsole::LauncherError::ProcessLaunchFailed)).unwrap();
            });

        let buffers = TestBuffers::default();
        let mut writer = SimpleWriter::new_test(&buffers);
        let result =
            run_non_interactive(launcher, vec!["bad".into()], || &[][..], &mut writer).await;

        assert_matches!(result, Err(fho::Error::Unexpected(_)));
    }

    #[fuchsia::test]
    async fn interactive_uses_pty_socket_and_returns_ok() {
        let client = fdomain_local::local_client_empty();
        let launcher =
            target_holders::fake_async_proxy::<fconsole::LauncherProxy>(client, async move |req| {
                let fconsole::LauncherRequest::Launch { payload, responder } = req else {
                    panic!("unexpected launcher request: {req:?}");
                };
                assert!(payload.args.is_none());
                assert!(payload.stopper.is_some());
                let Some(fconsole::IoHandles::PtySocket(mut server_sock)) = payload.io_handles
                else {
                    panic!("expected PtySocket");
                };
                let mut buf = [0u8; 4];
                server_sock.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"ping");
                server_sock.fdomain_write_all(b"pong").await.unwrap();
                server_sock.close().await.unwrap();
                responder.send(Ok(130)).unwrap();
            });

        let buffers = TestBuffers::default();
        let mut writer = SimpleWriter::new_test(&buffers);
        run_interactive(
            launcher,
            |mut sock| async move {
                sock.fdomain_write_all(b"ping").await.unwrap();
                let mut reply = Vec::new();
                sock.read_to_end(&mut reply).await.unwrap();
                assert_eq!(reply.as_slice(), b"pong");
                Ok(())
            },
            &mut writer,
        )
        .await
        .expect("interactive run should succeed even on non-zero last exit code");
    }

    #[fuchsia::test]
    async fn non_interactive_transport_loss_exits_with_255() {
        let (client, disconnect, client_fut) = new_closable_client();
        let (launcher, _server_end) = client.create_proxy::<fconsole::LauncherMarker>();

        let buffers = TestBuffers::default();
        let mut writer = SimpleWriter::new_test(&buffers);
        let result = run_with_transport_drop(
            client_fut,
            disconnect,
            None,
            run_non_interactive(launcher, vec!["usb-cli".into()], || &[][..], &mut writer),
        )
        .await;

        assert_matches!(result, Err(fho::Error::ExitWithCode(TRANSPORT_LOST_EXIT_CODE)));
        assert!(buffers.into_stderr_str().contains("Connection to the device has been lost"));
    }

    #[fuchsia::test]
    async fn non_interactive_transport_io_error_exits_with_255() {
        let (client, disconnect, client_fut) = new_closable_client();
        let (launcher, _server_end) = client.create_proxy::<fconsole::LauncherMarker>();

        let buffers = TestBuffers::default();
        let mut writer = SimpleWriter::new_test(&buffers);
        let result = run_with_transport_drop(
            client_fut,
            disconnect,
            Some(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "usb reset")),
            run_non_interactive(launcher, vec!["usb-cli".into()], || &[][..], &mut writer),
        )
        .await;

        assert_matches!(result, Err(fho::Error::ExitWithCode(TRANSPORT_LOST_EXIT_CODE)));
        assert!(buffers.into_stderr_str().contains("usb reset"));
    }

    #[fuchsia::test]
    async fn launch_console_transport_loss_maps_to_transport_lost() {
        let (client, disconnect, client_fut) = new_closable_client();
        let (launcher, _server_end) = client.create_proxy::<fconsole::LauncherMarker>();
        let options = fconsole::LaunchOptions {
            name: Some(CONSOLE_PROCESS_NAME.to_string()),
            ..Default::default()
        };

        let result = run_with_transport_drop(
            client_fut,
            disconnect,
            None,
            launch_console(&launcher, options),
        )
        .await;

        assert_matches!(
            result,
            Err(RunError::TransportLost(fdomain_client::Error::Transport(None)))
        );
    }

    #[fuchsia::test]
    async fn copy_socket_to_writer_transport_loss_maps_to_transport_lost() {
        let (client, disconnect, client_fut) = new_closable_client();
        let (stdout_client, _stdout_server) = client.create_stream_socket();

        let result = run_with_transport_drop(
            client_fut,
            disconnect,
            None,
            copy_socket_to_writer(stdout_client, "stdout", |_| Ok(())),
        )
        .await;

        assert_matches!(
            result,
            Err(RunError::TransportLost(fdomain_client::Error::Transport(None)))
        );
    }

    #[fuchsia::test]
    async fn forward_stdin_transport_loss_maps_to_transport_lost() {
        let (client, disconnect, client_fut) = new_closable_client();
        let (stdin_client, _stdin_server) = client.create_stream_socket();

        let result = run_with_transport_drop(
            client_fut,
            disconnect,
            None,
            forward_stdin(stdin_client, || &b"payload"[..]),
        )
        .await;

        assert_matches!(
            result,
            Err(RunError::TransportLost(fdomain_client::Error::Transport(None)))
        );
    }

    #[fuchsia::test]
    async fn interactive_transport_loss_exits_with_255() {
        let (client, disconnect, client_fut) = new_closable_client();
        let (launcher, _server_end) = client.create_proxy::<fconsole::LauncherMarker>();

        let buffers = TestBuffers::default();
        let mut writer = SimpleWriter::new_test(&buffers);
        let result = run_with_transport_drop(
            client_fut,
            disconnect,
            None,
            run_interactive(
                launcher,
                |mut sock| async move {
                    let mut buf = [0u8; 16];
                    sock.read(&mut buf).await.map_err(
                        |err| match fdomain_transport_error_from_io(&err) {
                            Some(transport_err) => RunError::TransportLost(transport_err.clone()),
                            None => RunError::Fho(fho::bug!(err)),
                        },
                    )?;
                    Ok(())
                },
                &mut writer,
            ),
        )
        .await;

        assert_matches!(result, Err(fho::Error::ExitWithCode(TRANSPORT_LOST_EXIT_CODE)));
        assert!(buffers.into_stderr_str().contains("Connection to the device has been lost"));
    }

    #[fuchsia::test]
    async fn error_chain_detects_fdomain_transport_loss() {
        let transport_io = std::io::Error::other(fdomain_client::Error::Transport(None));
        let chain: Vec<&dyn std::error::Error> =
            std::iter::successors(Some(&transport_io as &dyn std::error::Error), |err| {
                err.source()
            })
            .collect();
        assert_matches!(
            fdomain_transport_error_from_chain(chain.into_iter()),
            Some(fdomain_client::Error::Transport(None))
        );

        let other_io = std::io::Error::other("non-transport error");
        let other_chain: Vec<&dyn std::error::Error> =
            std::iter::successors(Some(&other_io as &dyn std::error::Error), |err| err.source())
                .collect();
        assert!(fdomain_transport_error_from_chain(other_chain.into_iter()).is_none());
    }

    #[fuchsia::test]
    async fn non_interactive_launcher_channel_closed_is_bug_not_255() {
        let client = fdomain_local::local_client_empty();
        let (launcher, server_end) = client.create_proxy::<fconsole::LauncherMarker>();
        drop(server_end);

        let buffers = TestBuffers::default();
        let mut writer = SimpleWriter::new_test(&buffers);
        let result =
            run_non_interactive(launcher, vec!["echo".into()], || &[][..], &mut writer).await;

        assert_matches!(result, Err(fho::Error::Unexpected(_)));
    }

    #[fuchsia::test]
    async fn write_and_flush_broken_pipe_exits_with_141() {
        struct BrokenPipeWriter;

        impl std::io::Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "broken pipe"))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut writer = BrokenPipeWriter;
        let result = write_and_flush(&mut writer, b"data");
        assert_matches!(result, Err(fho::Error::ExitWithCode(BROKEN_PIPE_EXIT_CODE)));
    }
}
