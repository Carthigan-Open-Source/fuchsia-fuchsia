// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use crate::config::SshConfig;
use ffx_config::EnvironmentContext;
use netext::ScopedSocketAddr;
use safe_string::TermSafe;
use std::collections::hash_map::DefaultHasher;
use std::fs::{OpenOptions, TryLockError};
use std::hash::{Hash, Hasher};
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::time::timeout;

const SSH_PRIV: &str = "ssh.priv";
pub const SSH_AUTH_SOCK: &str = "ssh.auth-sock";
pub const SSH_CONTROLMASTER_MODE: &str = "ssh.controlmaster.mode";
pub const SSH_CONTROLMASTER_PATH: &str = "ssh.controlmaster.path";
pub const SSH_CONTROLMASTER_DIR: &str = "ssh.controlmaster.dir";
pub const KEEPALIVE_TIMEOUT_CONFIG: &str = "ssh.keepalive_timeout";
pub const CONNECT_TIMEOUT_CONFIG: &str = "ssh.connect_timeout";
pub const CONNECTION_ATTEMPTS_CONFIG: &str = "ssh.connection_attempts";
pub const IDENTITIES_ONLY_CONFIG: &str = "ssh.identities_only";
pub const SSH_IDENTITIES_ONLY: &str = "ssh.identities-only";

#[derive(Error, Debug)]
pub enum SshCommandError {
    #[error("Missing SSH command")]
    MissingSshCommand,
    #[error("SSH configuration error")]
    Config(#[from] crate::config::SshConfigError),
    #[error("FFX configuration error")]
    FfxConfig(#[from] ffx_config::ConfigError),
    #[error("ControlMaster management error")]
    ControlMaster(#[from] ManageSshControlMasterError),
}

#[derive(Error, Debug, Hash, Clone, PartialEq, Eq)]
pub enum SshError {
    /// An unclassified SSH error. The inner `String` retains the raw unescaped value for
    /// equality/hashing; [`std::fmt::Display`] escapes terminal control characters via
    /// [`TermSafe::from_str_escaped`].
    #[error("unknown ssh error: {}", TermSafe::from_str_escaped(.0))]
    Unknown(String),
    #[error("permission denied")]
    PermissionDenied,
    #[error("connection refused")]
    ConnectionRefused,
    #[error("unknown name or service")]
    UnknownNameOrService,
    #[error("timeout")]
    Timeout,
    #[error("key verification failure")]
    KeyVerificationFailure,
    #[error("no route to host")]
    NoRouteToHost,
    #[error("network unreachable")]
    NetworkUnreachable,
    #[error("invalid argument")]
    InvalidArgument,
    #[error("target not compatible")]
    TargetIncompatible,
    #[error("connection closed by remote host")]
    ConnectionClosedByRemoteHost,
}

impl From<String> for SshError {
    fn from(s: String) -> Self {
        if s.contains("Permission denied") {
            return Self::PermissionDenied;
        }
        if s.contains("Connection refused") {
            return Self::ConnectionRefused;
        }
        if s.contains("Name or service not known") {
            return Self::UnknownNameOrService;
        }
        if s.contains("Connection timed out") {
            return Self::Timeout;
        }
        if s.contains("Host key verification failed") {
            return Self::KeyVerificationFailure;
        }
        if s.contains("No route to host") {
            return Self::NoRouteToHost;
        }
        if s.contains("Network is unreachable") {
            return Self::NetworkUnreachable;
        }
        if s.contains("Invalid argument") {
            return Self::InvalidArgument;
        }
        if s.contains("not compatible") {
            return Self::TargetIncompatible;
        }
        if s.contains("Connection closed by remote host") {
            return Self::ConnectionClosedByRemoteHost;
        }
        return Self::Unknown(s);
    }
}

impl From<&str> for SshError {
    fn from(s: &str) -> Self {
        Self::from(s.to_owned())
    }
}

pub fn get_ssh_key_paths_from_env(
    env: &EnvironmentContext,
) -> Result<Vec<String>, SshCommandError> {
    env.query(SSH_PRIV).build().get_file(env).map_err(SshCommandError::FfxConfig)
}

fn apply_auth_sock(cmd: &mut Command, context: &EnvironmentContext) {
    if let Ok(path) = context.get::<String, _>(SSH_AUTH_SOCK) {
        log::debug!("SSH_AUTH_SOCK retrieved via config: {}", path);
        cmd.env("SSH_AUTH_SOCK", path.as_str());
        if !std::fs::exists(path.as_str()).unwrap() {
            log::warn!("SSH_AUTH_SOCK file does not exist at: {}", path);
        }
    }
}

pub fn is_identities_only(context: &EnvironmentContext) -> Result<Option<bool>, SshCommandError> {
    if let Ok(identities_only) = context.get::<bool, _>(SSH_IDENTITIES_ONLY) {
        return Ok(Some(identities_only));
    }
    if let Ok(identities_only) = context.get::<bool, _>(IDENTITIES_ONLY_CONFIG) {
        return Ok(Some(identities_only));
    }
    Ok(None)
}

async fn build_ssh_command_with_ssh_path(
    ssh_path: &str,
    addr: ScopedSocketAddr,
    command: Vec<&str>,
    env: &EnvironmentContext,
) -> Result<Command, SshCommandError> {
    let mut config = SshConfig::new()?;
    build_ssh_command_with_ssh_config(ssh_path, addr, &mut config, command, env).await
}

pub async fn build_ssh_command_with_env(
    ssh_path: &str,
    addr: ScopedSocketAddr,
    env: &EnvironmentContext,
    command: Vec<&str>,
) -> Result<Command, SshCommandError> {
    let mut ssh_config = SshConfig::new()?;
    build_ssh_command_with_ssh_config_and_env(ssh_path, addr, &mut ssh_config, command, env).await
}

pub async fn build_ssh_command_with_ssh_config(
    ssh_path: &str,
    addr: ScopedSocketAddr,
    config: &mut SshConfig,
    command: Vec<&str>,
    env: &EnvironmentContext,
) -> Result<Command, SshCommandError> {
    build_ssh_command_with_ssh_config_and_env(ssh_path, addr, config, command, env).await
}

fn get_addr_port(addr: &ScopedSocketAddr) -> (String, String) {
    let mut addr_str = format!("{}", addr);
    let colon_port = addr_str.split_off(addr_str.rfind(':').expect("socket format includes port"));

    // Remove the enclosing [] used in IPv6 socketaddrs
    let addr_start = if addr_str.starts_with("[") { 1 } else { 0 };
    let addr_end = addr_str.len() - if addr_str.ends_with("]") { 1 } else { 0 };
    let addr_arg = addr_str[addr_start..addr_end].to_string();

    (addr_arg, colon_port[1..].to_string())
}

const CONTROLMASTER_DIR_MODE: u32 = 0o700;
const CONTROLMASTER_LOCK_MODE: u32 = 0o600;
const CONTROLMASTER_PROBE_TIMEOUT: Duration = Duration::from_millis(100);
const CONTROLMASTER_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const CONTROLMASTER_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, PartialEq, Eq)]
enum ControlMasterSocketState {
    Live,
    Stale,
    Missing,
}

async fn probe_controlmaster_socket(path: &Path) -> std::io::Result<ControlMasterSocketState> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(ControlMasterSocketState::Missing);
        }
        Err(error) => return Err(error),
    };

    if !metadata.file_type().is_socket() {
        return Err(std::io::Error::new(
            ErrorKind::AlreadyExists,
            format!("ControlMaster path {} exists and is not a Unix domain socket", path.display()),
        ));
    }

    match timeout(CONTROLMASTER_PROBE_TIMEOUT, UnixStream::connect(path)).await {
        Ok(Ok(_stream)) => Ok(ControlMasterSocketState::Live),
        // On Linux AF_UNIX stream sockets, a saturated listener accept queue makes non-blocking
        // connect return EAGAIN / WouldBlock immediately (mio only awaits EINPROGRESS, which hits
        // Err(_elapsed) on BSD/macOS). A dead socket returns ECONNREFUSED immediately.
        Err(_elapsed) => Ok(ControlMasterSocketState::Live),
        Ok(Err(error)) => match error.kind() {
            ErrorKind::WouldBlock => Ok(ControlMasterSocketState::Live),
            // Closing an AF_UNIX listener while an unaccepted embryonic connection is queued sets
            // ECONNRESET (`ConnectionReset`, or `ConnectionAborted` on BSD/macOS) via SO_ERROR.
            ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted => Ok(ControlMasterSocketState::Stale),
            ErrorKind::NotFound => Ok(ControlMasterSocketState::Missing),
            _ => Err(error),
        },
    }
}

// Advisory `flock(2)` locks belong to the kernel open file description (`struct file`) rather than
// a single descriptor: simply closing the parent's descriptor leaves the lock held if a concurrent
// thread's `fork()` child briefly inherited a duplicate descriptor before `execve()` closes
// `O_CLOEXEC` files. Calling `unlock()` (`LOCK_UN`) releases the lock immediately across all
// duplicated descriptors.
struct LockedFile(std::fs::File);

impl Drop for LockedFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

enum ControlMasterLock {
    Uncontended(LockedFile),
    AfterWait(LockedFile),
    TimedOut,
}

fn try_lock_nonblocking(file: &std::fs::File) -> std::io::Result<bool> {
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Error(error)) if error.kind() == ErrorKind::Interrupted => continue,
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

async fn acquire_controlmaster_lock(
    lock_path: &Path,
    lock_timeout: Duration,
) -> std::io::Result<ControlMasterLock> {
    // Open with `O_NOFOLLOW` to reject symlinks and `O_NONBLOCK` so opening a FIFO planted at
    // `lock_path` cannot block before `is_file()` rejects it. The `.lock` file is deliberately
    // never unlinked: removing an `flock` lockfile while other callers open the path lets
    // concurrent callers lock distinct inodes and reintroduces the startup race.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(CONTROLMASTER_LOCK_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(lock_path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::AlreadyExists,
            format!("ControlMaster lock path {} is not a regular file", lock_path.display()),
        ));
    }
    if try_lock_nonblocking(&file)? {
        return Ok(ControlMasterLock::Uncontended(LockedFile(file)));
    }

    let deadline = Instant::now() + lock_timeout;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Ok(ControlMasterLock::TimedOut);
        }
        tokio::time::sleep((deadline - now).min(CONTROLMASTER_LOCK_POLL_INTERVAL)).await;
        if try_lock_nonblocking(&file)? {
            return Ok(ControlMasterLock::AfterWait(LockedFile(file)));
        }
    }
}

async fn spawn_controlmaster(
    env: &EnvironmentContext,
    ssh_path: &str,
    controlmaster_dir: PathBuf,
    ssh_keys: &[String],
    addr: &ScopedSocketAddr,
    config: &SshConfig,
    lock_timeout: Duration,
) -> Result<Option<PathBuf>, SpawnControlMasterError> {
    // Okay we need to create the socket path, but unix sockets
    // have a limit of 109 characters, which an ipv6 address will eat the
    // vast majority of. Let's go ahead and hash it
    let mut hasher = DefaultHasher::new();
    addr.hash(&mut hasher);
    let hash_value = hasher.finish();
    log::info!("Checking ControlMaster for {}. Hash: {}", addr, hash_value);
    let socket_path = controlmaster_dir.join(hash_value.to_string());
    if socket_path.to_string_lossy().len() > MAX_SOCKET_LEN {
        return Err(SpawnControlMasterError::SocketPathTooLong {
            path: socket_path,
            max_allowed: MAX_SOCKET_LEN,
        });
    }

    if probe_controlmaster_socket(&socket_path).await? == ControlMasterSocketState::Live {
        log::debug!("ControlMaster for {} already active at: {}", addr, socket_path.display());
        return Ok(Some(socket_path));
    }

    // `DirBuilder::mode` applies only when creating new directories and does not revalidate the
    // owner or permissions of an existing `controlmaster_dir` (so `O_NOFOLLOW` below only protects
    // the final path component).
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(CONTROLMASTER_DIR_MODE) // Read, write, execute for owner only.
        .create(&controlmaster_dir)?;

    // Synchronize stale-socket unlinking and ControlMaster startup across concurrent ffx processes
    // and tasks targeting the same address. OpenSSH only binds and atomically links `socket_path`
    // after SSH authentication completes, so holding an exclusive advisory lock prevents both
    // TOCTOU unlinking of a freshly spawned socket and redundant `ssh -M -fN` handshakes. Bound
    // lock waiting so concurrent callers fall back to direct SSH (`Ok(None)`) instead of queueing
    // behind a stalled ~60s `ssh -M -fN` attempt against an unreachable target.
    let lock_path = controlmaster_dir.join(format!("{hash_value}.lock"));
    let (_lock_file, waited_for_lock) =
        match acquire_controlmaster_lock(&lock_path, lock_timeout).await? {
            ControlMasterLock::Uncontended(file) => (file, false),
            ControlMasterLock::AfterWait(file) => (file, true),
            ControlMasterLock::TimedOut => {
                log::info!(
                    "Timed out waiting for ControlMaster lock for {}; falling back to direct SSH",
                    addr
                );
                return Ok(None);
            }
        };

    match probe_controlmaster_socket(&socket_path).await? {
        ControlMasterSocketState::Live => {
            log::debug!("ControlMaster for {} already active at: {}", addr, socket_path.display());
            return Ok(Some(socket_path));
        }
        ControlMasterSocketState::Stale => {
            log::info!(
                "Removing stale ControlMaster socket for {} at: {}",
                addr,
                socket_path.display()
            );
            if let Err(error) = std::fs::remove_file(&socket_path)
                && error.kind() != ErrorKind::NotFound
            {
                return Err(error.into());
            }
        }
        ControlMasterSocketState::Missing => {}
    }

    if waited_for_lock {
        log::info!(
            "ControlMaster socket for {} still unavailable after waiting for lock; falling back to direct SSH",
            addr
        );
        return Ok(None);
    }

    let mut c = Command::new(ssh_path);
    c.kill_on_drop(true);
    // Avoid inheriting SSH_AUTH_SOCK from the process environment unless explicitly configured via
    // ssh.auth-sock.
    c.env_remove("SSH_AUTH_SOCK");
    apply_auth_sock(&mut c, env);
    // Enable ControlMaster
    c.arg("-M");
    // ControlMaster path
    c.arg("-S");
    c.arg(&socket_path);
    // Forks SSH into the background and prevents it from executing a remote command.
    // This keeps the ControlMaster connection open without an interactive shell.
    c.arg("-fN");
    // Keep the connection alive for 5 minutes max
    c.args(["-o", "ControlPersist=5m"]);
    // No config file
    c.args(["-F", "none"]);
    // Use our custom Ssh Config
    c.args(config.to_args());

    // Add identity keys
    for key in ssh_keys {
        c.arg("-i").arg(key);
    }

    let (addr_arg, port_arg) = get_addr_port(addr);
    c.arg("-p").arg(port_arg);
    c.arg(addr_arg);

    log::debug!("Spawning ssh command for ControlMaster");
    c.stdout(std::process::Stdio::null());
    c.stderr(std::process::Stdio::piped());
    c.stdin(std::process::Stdio::null());
    let output = c.output().await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let ssherr = SshError::from(stderr);
        return Err(SpawnControlMasterError::ControlMasterStartError(ssherr));
    }

    Ok(Some(socket_path))
}

#[derive(Debug)]
pub enum ControlMasterMode {
    None,
    Explicit,
    Managed,
}

#[derive(Error, Debug)]
pub enum ParseControlMasterModeError {
    #[error("Invalid ssh ControlMaster mode: {}", mode)]
    InvalidMode { mode: String },
}

#[derive(Error, Debug)]
pub enum ManageSshControlMasterError {
    #[error("ssh ControlMaster directory was not specified")]
    ControlMasterDirNotSpecified,
    #[error("ssh ControlMaster path was not specified")]
    ControlMasterPathNotSpecified,
    #[error("Error parsing ssh ControlMaster mode")]
    ParseError(#[from] ParseControlMasterModeError),
    #[error("Error reading configuration")]
    ConfigError(#[from] ffx_config::ConfigError),
    #[error("Error spawning ssh control master")]
    SpawnError(#[from] SpawnControlMasterError),
}

const MAX_SOCKET_LEN: usize = 100;

#[derive(Error, Debug)]
pub enum SpawnControlMasterError {
    #[error("parsing ssh configuration")]
    ParseSshConfig(#[from] crate::config::SshConfigError),
    #[error("Socket path \"{path}\" is too long. Maximum is {max_allowed}")]
    SocketPathTooLong { path: PathBuf, max_allowed: usize },
    #[error("failed to start")]
    ControlMasterStartError(#[source] SshError),
    #[error("io error")]
    IOError(#[from] std::io::Error),
}

impl TryFrom<String> for ControlMasterMode {
    type Error = ParseControlMasterModeError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "explicit" => Ok(Self::Explicit),
            "managed" => Ok(Self::Managed),
            "none" => Ok(Self::None),
            other => Err(ParseControlMasterModeError::InvalidMode { mode: other.to_owned() }),
        }
    }
}

impl ControlMasterMode {
    pub fn from_env(env: &EnvironmentContext) -> Result<Self, ManageSshControlMasterError> {
        let controlmaster_mode_string: Option<String> = env.get(SSH_CONTROLMASTER_MODE)?;
        match controlmaster_mode_string {
            None => {
                if env.is_isolated() {
                    Ok(Self::None)
                } else {
                    Ok(Self::Managed)
                }
            }
            Some(v) => Ok(Self::try_from(v)?),
        }
    }
}

async fn get_controlmaster_path(
    env: &EnvironmentContext,
    ssh_path: &str,
    addr: &ScopedSocketAddr,
    ssh_keys: &Vec<String>,
    config: &SshConfig,
) -> Result<Option<PathBuf>, ManageSshControlMasterError> {
    let controlmaster_mode = ControlMasterMode::from_env(env)?;

    match controlmaster_mode {
        ControlMasterMode::None => Ok(None),
        ControlMasterMode::Explicit => {
            // We are told to get the value explicitly
            // Map this error
            let path: Option<String> = env.get(SSH_CONTROLMASTER_PATH)?;
            let Some(path) = path else {
                return Err(ManageSshControlMasterError::ControlMasterPathNotSpecified);
            };
            Ok(Some(PathBuf::from(path)))
        }
        ControlMasterMode::Managed => {
            let controlmaster_dir: Option<String> = env.get(SSH_CONTROLMASTER_DIR)?;
            let Some(controlmaster_dir) = controlmaster_dir else {
                return Err(ManageSshControlMasterError::ControlMasterDirNotSpecified);
            };
            Ok(Box::pin(spawn_controlmaster(
                env,
                ssh_path,
                controlmaster_dir.into(),
                &ssh_keys,
                addr,
                config,
                CONTROLMASTER_LOCK_TIMEOUT,
            ))
            .await?)
        }
    }
}

/// Builds the ssh command using the specified ssh configuration and path to the ssh command.
async fn build_ssh_command_with_ssh_config_and_env(
    ssh_path: &str,
    addr: ScopedSocketAddr,
    config: &mut SshConfig,
    command: Vec<&str>,
    env: &EnvironmentContext,
) -> Result<Command, SshCommandError> {
    if ssh_path.is_empty() {
        return Err(SshCommandError::MissingSshCommand);
    }

    let keys = get_ssh_key_paths_from_env(env)?;
    if let Some(keepalive_timeout) = env.get::<Option<u64>, _>(KEEPALIVE_TIMEOUT_CONFIG)? {
        config.set_server_alive_count_max(keepalive_timeout as u16)?;
    }
    if let Some(connect_timeout) = env.get::<Option<u64>, _>(CONNECT_TIMEOUT_CONFIG)? {
        config.set("ConnectTimeout", connect_timeout.to_string())?;
    }
    if let Some(connection_attempts) = env.get::<Option<u64>, _>(CONNECTION_ATTEMPTS_CONFIG)? {
        config.set("ConnectionAttempts", connection_attempts.to_string())?;
    }
    if let Some(identities_only) = is_identities_only(env)? {
        let val = if identities_only { "yes" } else { "no" };
        config.set("IdentitiesOnly", val.to_string())?;
    }

    // Okay there are two ways we can get here
    // if we have config value ssh.target.control_path, dont spawn one, just use it
    // if we have config value ssh.controlmaster_dir, check the contents of that dir for a
    // properly named socket, use that one. Otherwise create one and then use iter
    // if neither of those config values are set, just dont use a ControlMaster
    let controlmaster_path = get_controlmaster_path(env, ssh_path, &addr, &keys, config).await?;

    let mut c = Command::new(ssh_path);
    // We want to avoid adding the SSH_AUTH_SOCK unless explicitly said to include it (the line
    // after this). Adding SSH_AUTH_SOCK can trigger 1 or more seconds delay depending on the
    // setup in use.
    c.env_remove("SSH_AUTH_SOCK");
    apply_auth_sock(&mut c, env);
    c.args(["-F", "none"]);
    c.args(config.to_args());

    // And then we'll just use the contromaster part from above here if it exists
    if let Some(control_path) = controlmaster_path {
        c.arg("-S");
        c.arg(control_path);
    }

    for key in keys {
        c.arg("-i").arg(key);
    }

    match addr.addr() {
        SocketAddr::V4(_) => c.arg("-o").arg("AddressFamily=inet"),
        SocketAddr::V6(_) => c.arg("-o").arg("AddressFamily=inet6"),
    };

    if ffx_config::logging::debugging_on(env) {
        c.arg("-vv");
    }

    let (addr_arg, port_arg) = get_addr_port(&addr);
    c.arg("-p").arg(port_arg);
    c.arg(addr_arg);

    c.args(&command);

    return Ok(c);
}

/// Build the ssh command using the default ssh command and configuration.
pub async fn build_ssh_command(
    env: &EnvironmentContext,
    addr: ScopedSocketAddr,
    command: Vec<&str>,
) -> Result<Command, SshCommandError> {
    build_ssh_command_with_ssh_path("ssh", addr, command, env).await
}

/// Queries the target's perspective of the host's IP address by invoking SSH with `echo $SSH_CONNECTION`.
pub async fn get_ssh_host_address(
    ssh_path: &str,
    addr: ScopedSocketAddr,
    env: &EnvironmentContext,
) -> Result<crate::parse::HostAddr, SshError> {
    let args = vec!["echo", "$SSH_CONNECTION"];
    let mut ssh = tokio::process::Command::from(
        build_ssh_command_with_env(ssh_path, addr, env, args)
            .await
            .map_err(|e| SshError::Unknown(e.to_string()))?,
    );

    let ssh_cmd = ssh
        .stdout(std::process::Stdio::piped())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    let mut child = ssh_cmd.spawn().map_err(|e| SshError::Unknown(e.to_string()))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| SshError::Unknown("unable to get stdout from target pipe".into()))?;

    let mut stdout = tokio::io::BufReader::with_capacity(crate::parse::BUFSIZE, stdout);
    let line = crate::parse::read_ssh_line_with_timeouts(&mut stdout)
        .await
        .map_err(|e| SshError::Unknown(format!("{e:?}")))?;

    line.split(" ")
        .next()
        .filter(|x| !x.is_empty())
        .map(|x| crate::parse::HostAddr(x.to_owned()))
        .ok_or_else(|| SshError::Unknown(format!("Could not parse {line:?}")))
}

/// Build the ssh command using a provided sshconfig file.
pub fn build_ssh_command_with_config_file(
    config_file: &PathBuf,
    addr: ScopedSocketAddr,
    command: Vec<&str>,
    env: &EnvironmentContext,
) -> Result<Command, SshCommandError> {
    let keys = get_ssh_key_paths_from_env(env)?;

    let mut c = Command::new("ssh");
    apply_auth_sock(&mut c, env);
    c.arg("-F").arg(config_file);

    for k in keys {
        c.arg("-i").arg(k);
    }

    let mut addr_str = format!("{}", addr);
    let colon_port = addr_str.split_off(addr_str.rfind(':').expect("socket format includes port"));

    // Remove the enclosing [] used in IPv6 socketaddrs
    let addr_start = if addr_str.starts_with("[") { 1 } else { 0 };
    let addr_end = addr_str.len() - if addr_str.ends_with("]") { 1 } else { 0 };
    let addr_arg = &addr_str[addr_start..addr_end];

    c.arg("-p").arg(&colon_port[1..]);
    c.arg(addr_arg);

    c.args(&command);

    return Ok(c);
}

#[cfg(test)]
mod test {
    use super::*;
    use anyhow::Result;
    use assert_matches::assert_matches;
    use ffx_config::TestEnv;
    use ffx_config::environment::TestEnvBuilder;
    use pretty_assertions::assert_eq;
    use std::future::{Future, poll_fn};
    use std::io::BufRead;
    use std::os::unix::net::{UnixListener, UnixStream as StdUnixStream};
    use tokio::net::UnixSocket;

    fn init_ssh_key(mut builder: TestEnvBuilder) -> Result<(TestEnvBuilder, PathBuf)> {
        let isolate_root = builder.isolate_root();
        let private_path = isolate_root.join("privatekey");
        std::fs::File::create(&private_path)?;

        let builder = builder.user_config(SSH_PRIV, private_path.to_string_lossy());
        Ok((builder, private_path))
    }

    #[fuchsia::test]
    async fn test_build_ssh_command_ipv4() {
        let builder = ffx_config::test_env();
        let (builder, key) = init_ssh_key(builder).unwrap();
        let env = builder.build().unwrap();

        let config = SshConfig::new().expect("default ssh config");
        let addr: SocketAddr = "192.168.0.1:22".parse().unwrap();

        let result = build_ssh_command(
            &env.context,
            ScopedSocketAddr::from_socket_addr(addr).unwrap(),
            vec!["ls"],
        )
        .await
        .unwrap();
        let actual_args: Vec<_> = result.as_std().get_args().map(|a| a.to_string_lossy()).collect();
        let mut expected_args: Vec<String> = vec!["-F".into(), "none".into()];
        expected_args.extend(config.to_args());
        expected_args.extend(
            [
                "-i",
                key.to_str().expect("valid path"),
                "-o",
                "AddressFamily=inet",
                "-p",
                "22",
                "192.168.0.1",
                "ls",
            ]
            .map(String::from),
        );
        assert_eq!(actual_args, expected_args);
    }

    #[fuchsia::test]
    async fn test_build_ssh_command_ipv6() {
        let builder = ffx_config::test_env();
        let (builder, key) = init_ssh_key(builder).unwrap();
        let env = builder.build().unwrap();

        let config = SshConfig::new().expect("default ssh config");
        let addr: SocketAddr = "[fe80::12%1]:8022".parse().unwrap();
        // This presumes the host device running the test is linux and has a `lo` loopback device.
        let result = build_ssh_command(
            &env.context,
            ScopedSocketAddr::from_socket_addr(addr).unwrap(),
            vec!["ls"],
        )
        .await
        .unwrap();
        let actual_args: Vec<_> = result.as_std().get_args().map(|a| a.to_string_lossy()).collect();
        let mut expected_args: Vec<String> = vec!["-F".into(), "none".into()];
        expected_args.extend(config.to_args());
        expected_args.extend(
            [
                "-i",
                key.to_str().expect("valid path"),
                "-o",
                "AddressFamily=inet6",
                "-p",
                "8022",
                "fe80::12%lo",
                "ls",
            ]
            .map(String::from),
        );
        assert_eq!(actual_args, expected_args);
    }

    #[fuchsia::test]
    async fn test_apply_auth_sock() {
        let mut builder = ffx_config::test_env();
        let expect_path =
            builder.isolate_root().join("ssh-auth.sock").to_string_lossy().to_string();

        let env = builder.user_config("ssh.auth-sock", expect_path.clone()).build().unwrap();

        let mut cmd = Command::new("env");
        apply_auth_sock(&mut cmd, &env.context);
        let lines = cmd
            .output()
            .await
            .unwrap()
            .stdout
            .lines()
            .filter_map(|res| res.ok())
            .collect::<Vec<_>>();

        let expected_var = format!("SSH_AUTH_SOCK={}", expect_path);
        assert!(
            lines.iter().any(|line| line.starts_with(&expected_var)),
            "Looking for {} in {}",
            expected_var,
            lines.join("\n")
        );
    }

    #[fuchsia::test]
    async fn test_build_ssh_command_with_ssh_config() {
        let builder = ffx_config::test_env();
        let (builder, _key) = init_ssh_key(builder).unwrap();
        let env = builder.build().unwrap();
        let mut config = SshConfig::new().expect("default ssh config");
        let addr: SocketAddr = "[fe80::12]:8022".parse().unwrap();

        // Override some options
        config.set("LogLevel", "DEBUG3").expect("setting loglevel");

        let result = build_ssh_command_with_ssh_config(
            "ssh",
            ScopedSocketAddr::from_socket_addr(addr).unwrap(),
            &mut config,
            vec!["ls"],
            &env.context,
        )
        .await
        .unwrap();
        let actual_args: Vec<_> =
            result.as_std().get_args().map(|a| a.to_string_lossy().to_string()).collect();

        // Check the default
        assert_eq!(config.get("CheckHostIP").expect("CheckHostIP value").unwrap(), "no");
        assert!(actual_args.contains(&"CheckHostIP=no".to_string()));

        // Check the override
        assert!(actual_args.contains(&"LogLevel=DEBUG3".to_string()));
    }

    #[fuchsia::test]
    fn test_host_pipe_err_from_str() {
        assert_eq!(SshError::from("Permission denied"), SshError::PermissionDenied);
        assert_eq!(SshError::from("Connection refused"), SshError::ConnectionRefused);
        assert_eq!(SshError::from("Name or service not known"), SshError::UnknownNameOrService);
        assert_eq!(SshError::from("Connection timed out"), SshError::Timeout);
        assert_eq!(
            SshError::from("Host key verification failedddddd"),
            SshError::KeyVerificationFailure
        );
        assert_eq!(SshError::from("There is No route to host"), SshError::NoRouteToHost);
        assert_eq!(SshError::from("The Network is unreachable"), SshError::NetworkUnreachable);
        assert_eq!(SshError::from("Invalid argument"), SshError::InvalidArgument);
        assert_eq!(SshError::from("ABI 123 is not compatible"), SshError::TargetIncompatible);

        let unknown_str = "OIHWOFIHOIWHFW";
        assert_eq!(SshError::from(unknown_str), SshError::Unknown(String::from(unknown_str)));
    }

    #[fuchsia::test]
    fn test_ssh_error_unknown_display_escapes_control_chars() {
        let raw = "banner\x1b[31m\nforged\r\u{009b}2J\x7f-日本語";
        let err = SshError::from(raw);
        assert_eq!(err, SshError::Unknown(raw.to_string()));
        assert_eq!(
            err.to_string(),
            "unknown ssh error: banner\\u{1b}[31m\\nforged\\r\\u{9b}2J\\u{7f}-日本語"
        );
    }

    #[test]
    fn test_get_addr_port_ipv4() {
        let addr: SocketAddr = "192.168.0.1:8022".parse().unwrap();
        let scoped_addr = ScopedSocketAddr::from_socket_addr(addr).unwrap();
        let (addr, port) = get_addr_port(&scoped_addr);
        assert_eq!(addr, "192.168.0.1");
        assert_eq!(port, "8022");
    }

    #[test]
    fn test_get_addr_port_ipv6() {
        let addr: SocketAddr = "[fe80::12%1]:8022".parse().unwrap();
        let scoped_addr = ScopedSocketAddr::from_socket_addr(addr).unwrap();
        let (addr, port) = get_addr_port(&scoped_addr);
        assert_eq!(addr, "fe80::12%lo");
        assert_eq!(port, "8022");
    }

    #[test]
    fn test_get_addr_port_ipv6_no_scope() {
        let addr: SocketAddr = "[fe80::12]:22".parse().unwrap();
        let scoped_addr = ScopedSocketAddr::from_socket_addr(addr).unwrap();
        let (addr, port) = get_addr_port(&scoped_addr);
        assert_eq!(addr, "fe80::12");
        assert_eq!(port, "22");
    }

    #[test]
    fn test_controlmaster_mode_try_from() {
        assert!(matches!(
            ControlMasterMode::try_from("explicit".to_string()).unwrap(),
            ControlMasterMode::Explicit
        ));
        assert!(matches!(
            ControlMasterMode::try_from("managed".to_string()).unwrap(),
            ControlMasterMode::Managed
        ));
        assert!(matches!(
            ControlMasterMode::try_from("none".to_string()).unwrap(),
            ControlMasterMode::None
        ));

        let result = ControlMasterMode::try_from("invalid-mode".to_string());
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(format!("{}", err), "Invalid ssh ControlMaster mode: invalid-mode");
    }

    #[fuchsia::test]
    async fn test_get_controlmaster_path_mode_none() {
        let env =
            ffx_config::test_env().user_config("ssh.controlmaster.mode", "none").build().unwrap();

        let addr: SocketAddr = "127.0.0.1:22".parse().unwrap();
        let scoped_addr = ScopedSocketAddr::from_socket_addr(addr).unwrap();
        let ssh_keys = vec!["key".to_string()];

        let res = get_controlmaster_path(
            &env.context,
            "ssh",
            &scoped_addr,
            &ssh_keys,
            &SshConfig::default(),
        )
        .await
        .unwrap();
        assert_eq!(res, None);
    }

    #[fuchsia::test]
    async fn test_get_controlmaster_path_mode_explicit() {
        let expected_path = "/tmp/test_socket";
        let env = ffx_config::test_env()
            .user_config("ssh.controlmaster.mode", "explicit")
            .user_config("ssh.controlmaster.path", expected_path)
            .build()
            .unwrap();

        let addr: SocketAddr = "127.0.0.1:22".parse().unwrap();
        let scoped_addr = ScopedSocketAddr::from_socket_addr(addr).unwrap();
        let ssh_keys = vec!["key".to_string()];

        let res = get_controlmaster_path(
            &env.context,
            "ssh",
            &scoped_addr,
            &ssh_keys,
            &SshConfig::default(),
        )
        .await
        .unwrap();
        assert_eq!(res, Some(PathBuf::from(expected_path)));
    }

    #[fuchsia::test]
    async fn test_get_controlmaster_path_mode_explicit_no_path() {
        let env = ffx_config::test_env()
            .user_config("ssh.controlmaster.mode", "explicit")
            .build()
            .unwrap();

        let addr: SocketAddr = "127.0.0.1:22".parse().unwrap();
        let scoped_addr = ScopedSocketAddr::from_socket_addr(addr).unwrap();
        let ssh_keys = vec!["key".to_string()];

        let res = get_controlmaster_path(
            &env.context,
            "ssh",
            &scoped_addr,
            &ssh_keys,
            &SshConfig::default(),
        )
        .await;
        assert!(matches!(res, Err(ManageSshControlMasterError::ControlMasterPathNotSpecified)));
    }

    #[fuchsia::test]
    #[ignore = "dir is compiled in so cannot be unset"]
    async fn test_get_controlmaster_path_mode_managed_no_dir() {
        let env = ffx_config::test_env()
            .user_config("ssh.controlmaster.mode", "managed")
            .build()
            .unwrap();

        let addr: SocketAddr = "127.0.0.1:22".parse().unwrap();
        let scoped_addr = ScopedSocketAddr::from_socket_addr(addr).unwrap();
        let ssh_keys = vec!["key".to_string()];

        let res = get_controlmaster_path(
            &env.context,
            "ssh",
            &scoped_addr,
            &ssh_keys,
            &SshConfig::default(),
        )
        .await;
        assert!(matches!(res, Err(ManageSshControlMasterError::ControlMasterDirNotSpecified)));
    }

    #[fuchsia::test]
    async fn test_get_controlmaster_path_socket_path_too_long() {
        let long_dir = "a".repeat(MAX_SOCKET_LEN);
        let env = ffx_config::test_env()
            .user_config("ssh.controlmaster.mode", "managed")
            .user_config("ssh.controlmaster.dir", long_dir)
            .build()
            .unwrap();

        let addr: SocketAddr = "127.0.0.1:22".parse().unwrap();
        let scoped_addr = ScopedSocketAddr::from_socket_addr(addr).unwrap();
        let ssh_keys = vec!["key".to_string()];

        let res = get_controlmaster_path(
            &env.context,
            "ssh",
            &scoped_addr,
            &ssh_keys,
            &SshConfig::default(),
        )
        .await;
        assert!(matches!(
            res,
            Err(ManageSshControlMasterError::SpawnError(
                SpawnControlMasterError::SocketPathTooLong { .. }
            ))
        ));
    }

    // Write executable scripts from a child shell so this test process never holds a writable file
    // descriptor to them; otherwise a concurrent test's `fork()` before `execve()` can inherit the
    // open descriptor and make `execve` fail with `ETXTBSY`.
    fn write_executable_script(path: &Path, script: &str) {
        let status = std::process::Command::new("sh")
            .args(["-c", r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#, "sh"])
            .arg(path)
            .arg(script)
            .status()
            .unwrap();
        assert!(status.success(), "writing {path:?}: {status}");
    }

    #[fuchsia::test]
    async fn test_spawn_controlmaster_auth_sock() {
        let temp = tempfile::tempdir().unwrap();
        let cm_dir = temp.path().join("cm");
        let recorded_sock = temp.path().join("recorded_sock");
        let mock_ssh = temp.path().join("mock_ssh.sh");

        let script = format!(
            "#!/bin/sh\nprintf '%s' \"${{SSH_AUTH_SOCK:-<unset>}}\" > \"{}\"\nexit 0\n",
            recorded_sock.display()
        );
        write_executable_script(&mock_ssh, &script);

        let addr: SocketAddr = "127.0.0.1:22".parse().unwrap();
        let scoped_addr = ScopedSocketAddr::from_socket_addr(addr).unwrap();
        let ssh_keys = vec!["key".to_string()];

        // 1. When ssh.auth-sock is not set in config, SSH_AUTH_SOCK is cleared for ControlMaster.
        let env_unset = ffx_config::test_env()
            .user_config("ssh.controlmaster.mode", "managed")
            .user_config("ssh.controlmaster.dir", cm_dir.to_string_lossy().to_string())
            .build()
            .unwrap();
        get_controlmaster_path(
            &env_unset.context,
            mock_ssh.to_str().unwrap(),
            &scoped_addr,
            &ssh_keys,
            &SshConfig::default(),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&recorded_sock).unwrap(), "<unset>");

        // 2. When ssh.auth-sock is set in config, SSH_AUTH_SOCK is passed to ControlMaster.
        let expected_sock = temp.path().join("custom_auth.sock");
        std::fs::write(&expected_sock, "").unwrap();
        let env_set = ffx_config::test_env()
            .user_config("ssh.controlmaster.mode", "managed")
            .user_config("ssh.controlmaster.dir", cm_dir.to_string_lossy().to_string())
            .user_config("ssh.auth-sock", expected_sock.to_string_lossy().to_string())
            .build()
            .unwrap();
        get_controlmaster_path(
            &env_set.context,
            mock_ssh.to_str().unwrap(),
            &scoped_addr,
            &ssh_keys,
            &SshConfig::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&recorded_sock).unwrap(),
            expected_sock.to_string_lossy()
        );
    }

    struct ControlMasterTestFixture {
        test_env: TestEnv,
        root_dir: PathBuf,
        controlmaster_dir: PathBuf,
        scoped_address: ScopedSocketAddr,
        socket_path: PathBuf,
        lock_path: PathBuf,
        ssh_keys: Vec<String>,
        ssh_config: SshConfig,
    }

    impl ControlMasterTestFixture {
        fn new() -> Self {
            let mut builder = ffx_config::test_env();
            let root_dir = builder.isolate_root().to_path_buf();
            let controlmaster_dir = root_dir.join("controlmaster");
            std::fs::create_dir_all(&controlmaster_dir).unwrap();

            let address: SocketAddr = "127.0.0.1:22".parse().unwrap();
            let scoped_address = ScopedSocketAddr::from_socket_addr(address).unwrap();
            let mut hasher = DefaultHasher::new();
            scoped_address.hash(&mut hasher);
            let hash_value = hasher.finish();
            let socket_path = controlmaster_dir.join(hash_value.to_string());
            let lock_path = controlmaster_dir.join(format!("{hash_value}.lock"));

            let test_env = builder
                .user_config(SSH_CONTROLMASTER_MODE, "managed")
                .user_config(SSH_CONTROLMASTER_DIR, controlmaster_dir.to_string_lossy().to_string())
                .build()
                .unwrap();

            Self {
                test_env,
                root_dir,
                controlmaster_dir,
                scoped_address,
                socket_path,
                lock_path,
                ssh_keys: vec!["key".to_string()],
                ssh_config: SshConfig::default(),
            }
        }

        fn lock_file(&self) -> LockedFile {
            let file = std::fs::File::create(&self.lock_path).unwrap();
            file.try_lock().unwrap();
            LockedFile(file)
        }

        fn close_listener(&self, listener: UnixListener) {
            drop(listener);
            // Parallel tests in the same process that call `Command::output()` briefly duplicate
            // open file descriptors between `fork()` and `execve()` (until `SOCK_CLOEXEC` closes
            // them). Wait until any concurrent `fork` child has completed `execve` so the kernel
            // has fully released `listener`.
            loop {
                match StdUnixStream::connect(&self.socket_path) {
                    Ok(_stream) => std::thread::yield_now(),
                    Err(error) => {
                        assert_eq!(error.kind(), ErrorKind::ConnectionRefused);
                        break;
                    }
                }
            }
        }

        fn create_stale_socket(&self) {
            self.close_listener(UnixListener::bind(&self.socket_path).unwrap());
        }

        fn write_mock_ssh(&self, script: &str) -> PathBuf {
            let mock_ssh = self.root_dir.join("mock_ssh.sh");
            write_executable_script(&mock_ssh, script);
            mock_ssh
        }

        async fn controlmaster_path(
            &self,
            ssh_path: &str,
        ) -> Result<Option<PathBuf>, ManageSshControlMasterError> {
            get_controlmaster_path(
                &self.test_env.context,
                ssh_path,
                &self.scoped_address,
                &self.ssh_keys,
                &self.ssh_config,
            )
            .await
        }
    }

    struct PidFileCleanup(PathBuf);

    impl Drop for PidFileCleanup {
        fn drop(&mut self) {
            let Ok(contents) = std::fs::read_to_string(&self.0) else {
                return;
            };
            for pid in contents.split_whitespace() {
                let _ = std::process::Command::new("kill").arg(pid).status();
            }
        }
    }

    #[fuchsia::test]
    async fn test_spawn_controlmaster_replaces_stale_socket() {
        let fixture = ControlMasterTestFixture::new();
        fixture.create_stale_socket();

        let invocations_file = fixture.root_dir.join("invocations");
        let script = format!(
            "#!/bin/sh\nif [ -e \"{}\" ]; then\n  printf 'stale_still_exists\\n' >> \"{}\"\n  exit 1\nfi\nprintf 'spawned\\n' >> \"{}\"\nexit 0\n",
            fixture.socket_path.display(),
            invocations_file.display(),
            invocations_file.display(),
        );
        let mock_ssh = fixture.write_mock_ssh(&script);

        let result = fixture.controlmaster_path(mock_ssh.to_str().unwrap()).await.unwrap();

        assert_eq!(result, Some(fixture.socket_path));
        let invocations = std::fs::read_to_string(&invocations_file).unwrap_or_default();
        assert_eq!(invocations, "spawned\n");
    }

    #[fuchsia::test]
    async fn test_probe_controlmaster_socket_listener_closed_mid_connect_is_stale() {
        let fixture = ControlMasterTestFixture::new();
        let mut listener = Some(UnixListener::bind(&fixture.socket_path).unwrap());

        // Note: On Linux, non-blocking `AF_UNIX` `connect(2)` finishes synchronously and queues an
        // embryonic connection on `listener`; the first poll is `Pending` only because
        // `tokio::net::UnixStream::connect` awaits its initial epoll write-readiness notification
        // before checking `SO_ERROR`. Closing `listener` in that window makes the kernel set
        // `SO_ERROR = ECONNRESET` (`Stale`). If a future tokio version checks readiness
        // immediately on the first poll, `listener` is still open and `Live` is also valid.
        let mut closed_while_pending = false;
        let mut probe_future = std::pin::pin!(probe_controlmaster_socket(&fixture.socket_path));
        let state = poll_fn(|context| {
            let poll = probe_future.as_mut().poll(context);
            if let Some(bound_listener) = listener.take()
                && poll.is_pending()
            {
                closed_while_pending = true;
                fixture.close_listener(bound_listener);
            }
            poll
        })
        .await
        .unwrap();

        let expected = if closed_while_pending {
            ControlMasterSocketState::Stale
        } else {
            ControlMasterSocketState::Live
        };
        assert_eq!(state, expected);
    }

    #[fuchsia::test]
    async fn test_probe_controlmaster_socket_saturated_backlog_is_live() {
        let fixture = ControlMasterTestFixture::new();
        let socket = UnixSocket::new_stream().unwrap();
        socket.bind(&fixture.socket_path).unwrap();
        let _listener = socket.listen(1).unwrap();

        let mut _pending_clients = Vec::new();
        let mut backlog_saturated = false;
        for _ in 0..16 {
            match timeout(CONTROLMASTER_PROBE_TIMEOUT, UnixStream::connect(&fixture.socket_path))
                .await
            {
                Ok(Ok(stream)) => _pending_clients.push(stream),
                Ok(Err(error)) if error.kind() == ErrorKind::WouldBlock => {
                    backlog_saturated = true;
                    break;
                }
                Err(_elapsed) => {
                    backlog_saturated = true;
                    break;
                }
                Ok(Err(error)) => panic!("unexpected connect error: {error}"),
            }
        }
        assert!(backlog_saturated, "listener accept backlog did not saturate");

        let state = probe_controlmaster_socket(&fixture.socket_path).await.unwrap();
        assert_eq!(state, ControlMasterSocketState::Live);
    }

    #[fuchsia::test]
    async fn test_spawn_controlmaster_keeps_live_socket() {
        let fixture = ControlMasterTestFixture::new();
        let _live_listener = UnixListener::bind(&fixture.socket_path).unwrap();

        let nonexistent_ssh = fixture.root_dir.join("nonexistent_ssh");
        let result = fixture.controlmaster_path(nonexistent_ssh.to_str().unwrap()).await.unwrap();

        assert_eq!(result, Some(fixture.socket_path.clone()));
        assert!(
            StdUnixStream::connect(&fixture.socket_path).is_ok(),
            "Live socket must remain intact"
        );
    }

    #[fuchsia::test]
    async fn test_spawn_controlmaster_concurrent_callers_stale_socket() {
        let fixture = ControlMasterTestFixture::new();
        fixture.create_stale_socket();

        let invocations_file = fixture.root_dir.join("invocations");
        let bind_request_file = fixture.root_dir.join("bind_request");
        let bind_complete_file = fixture.root_dir.join("bind_complete");
        let daemon_pid_file = fixture.root_dir.join("daemon_pid");
        let _pid_cleanup = PidFileCleanup(daemon_pid_file.clone());

        // Also fork a background sleep with stderr closed (mimicking `ssh -fN` with
        // ControlPersist) to verify the advisory lock fd is closed on exec (CLOEXEC) and not held
        // by backgrounded child processes.
        let script = format!(
            "#!/bin/sh\nif [ -e \"{socket}\" ]; then\n  printf 'stale_still_exists\\n' >> \"{invocations}\"\n  exit 1\nfi\nprintf 'spawned\\n' >> \"{invocations}\"\n(exec >/dev/null 2>&1 </dev/null; sleep 30 & printf '%s\\n' \"$!\" >> \"{pid_file}\")\n: > \"{bind_request}\"\nwhile [ ! -e \"{bind_complete}\" ]; do\n  sleep 0.01\ndone\nexit 0\n",
            socket = fixture.socket_path.display(),
            invocations = invocations_file.display(),
            pid_file = daemon_pid_file.display(),
            bind_request = bind_request_file.display(),
            bind_complete = bind_complete_file.display(),
        );
        let mock_ssh = fixture.write_mock_ssh(&script);
        let ssh_binary = mock_ssh.to_str().unwrap();

        let socket_path_for_task = fixture.socket_path.clone();
        let binder_task = fuchsia_async::Task::spawn(async move {
            loop {
                if bind_request_file.exists() {
                    // Pause briefly while the first caller holds the ControlMaster lock so the
                    // concurrent second caller is guaranteed to contend on it.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let bind_result = UnixListener::bind(&socket_path_for_task);
                    std::fs::write(&bind_complete_file, "ok").unwrap();
                    return bind_result;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });

        let (first_result, second_result) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                fixture.controlmaster_path(ssh_binary),
                fixture.controlmaster_path(ssh_binary)
            )
        })
        .await
        .expect("concurrent controlmaster_path calls timed out");

        assert_eq!(first_result.unwrap(), Some(fixture.socket_path.clone()));
        assert_eq!(second_result.unwrap(), Some(fixture.socket_path.clone()));

        let _live_listener = timeout(Duration::from_secs(5), binder_task)
            .await
            .expect("binder task timed out")
            .expect("UnixListener::bind failed");
        let invocations = std::fs::read_to_string(&invocations_file).unwrap_or_default();
        assert_eq!(
            invocations.lines().collect::<Vec<_>>(),
            vec!["spawned"],
            "Concurrent callers must spawn exactly one replacement ControlMaster"
        );
        assert!(
            StdUnixStream::connect(&fixture.socket_path).is_ok(),
            "Newly spawned ControlMaster socket must remain live and not be unlinked by second caller"
        );
    }

    #[fuchsia::test]
    async fn test_spawn_controlmaster_rejects_non_socket_file() {
        let fixture = ControlMasterTestFixture::new();
        std::fs::write(&fixture.socket_path, "not a socket").unwrap();

        let result = fixture.controlmaster_path("ssh").await;

        assert_matches!(
            result,
            Err(ManageSshControlMasterError::SpawnError(SpawnControlMasterError::IOError(ref err)))
                if err.kind() == ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read_to_string(&fixture.socket_path).unwrap(), "not a socket");

        std::fs::remove_file(&fixture.socket_path).unwrap();
        let target_socket = fixture.root_dir.join("target.sock");
        let _live_listener = UnixListener::bind(&target_socket).unwrap();
        std::os::unix::fs::symlink(&target_socket, &fixture.socket_path).unwrap();

        let symlink_result = fixture.controlmaster_path("ssh").await;

        assert_matches!(
            symlink_result,
            Err(ManageSshControlMasterError::SpawnError(SpawnControlMasterError::IOError(ref err)))
                if err.kind() == ErrorKind::AlreadyExists
        );
        assert!(std::fs::symlink_metadata(&fixture.socket_path).unwrap().file_type().is_symlink());
        assert!(StdUnixStream::connect(&target_socket).is_ok());

        std::fs::remove_file(&fixture.socket_path).unwrap();
        fixture.create_stale_socket();
        let lock_target = fixture.root_dir.join("lock_target");
        std::os::unix::fs::symlink(&lock_target, &fixture.lock_path).unwrap();

        let symlink_lock_result = fixture.controlmaster_path("ssh").await;

        assert_matches!(
            symlink_lock_result,
            Err(ManageSshControlMasterError::SpawnError(SpawnControlMasterError::IOError(_)))
        );
        assert!(!lock_target.exists());
        assert!(std::fs::symlink_metadata(&fixture.socket_path).unwrap().file_type().is_socket());

        std::fs::remove_file(&fixture.lock_path).unwrap();
        let mkfifo_status =
            std::process::Command::new("mkfifo").arg(&fixture.lock_path).status().unwrap();
        assert!(mkfifo_status.success(), "mkfifo failed: {mkfifo_status}");

        let fifo_lock_result = timeout(Duration::from_secs(5), fixture.controlmaster_path("ssh"))
            .await
            .expect("FIFO lock path blocked");

        assert_matches!(
            fifo_lock_result,
            Err(ManageSshControlMasterError::SpawnError(SpawnControlMasterError::IOError(ref err)))
                if !cfg!(target_os = "linux") || err.kind() == ErrorKind::AlreadyExists
        );
        assert!(std::fs::symlink_metadata(&fixture.socket_path).unwrap().file_type().is_socket());
    }

    #[fuchsia::test]
    async fn test_spawn_controlmaster_lock_timeout_falls_back_to_direct_ssh() {
        let fixture = ControlMasterTestFixture::new();
        let _held_lock = fixture.lock_file();
        let nonexistent_ssh = fixture.root_dir.join("nonexistent_ssh");

        let result = timeout(
            Duration::from_secs(5),
            spawn_controlmaster(
                &fixture.test_env.context,
                nonexistent_ssh.to_str().unwrap(),
                fixture.controlmaster_dir.clone(),
                &fixture.ssh_keys,
                &fixture.scoped_address,
                &fixture.ssh_config,
                Duration::from_millis(50),
            ),
        )
        .await
        .expect("spawn_controlmaster timed out")
        .unwrap();

        assert_eq!(result, None);
    }

    #[fuchsia::test]
    async fn test_spawn_controlmaster_contended_lock_without_socket_skips_retry() {
        let fixture = ControlMasterTestFixture::new();
        let mut held_lock = Some(fixture.lock_file());
        let nonexistent_ssh = fixture.root_dir.join("nonexistent_ssh");

        // Release `held_lock` after the first poll (once `acquire_controlmaster_lock` has observed
        // `WouldBlock` synchronously) without creating `socket_path`, simulating a failed prior
        // spawn.
        let mut controlmaster_future =
            std::pin::pin!(fixture.controlmaster_path(nonexistent_ssh.to_str().unwrap()));
        let result = timeout(
            Duration::from_secs(5),
            poll_fn(|context| {
                let poll = controlmaster_future.as_mut().poll(context);
                held_lock.take();
                poll
            }),
        )
        .await
        .expect("controlmaster_path timed out")
        .unwrap();

        assert_eq!(result, None);
    }

    #[fuchsia::test]
    async fn test_locked_file_drop_releases_flock_across_duplicated_fd() {
        let fixture = ControlMasterTestFixture::new();
        let ControlMasterLock::Uncontended(locked_file) =
            acquire_controlmaster_lock(&fixture.lock_path, CONTROLMASTER_LOCK_TIMEOUT)
                .await
                .unwrap()
        else {
            panic!("expected uncontended lock");
        };

        // `File::try_clone` duplicates (`dup(2)`) the descriptor onto the same kernel open file
        // description (`struct file`), matching a concurrent sibling thread's `fork()` child
        // before `execve()` closes `O_CLOEXEC` descriptors.
        let duplicated_fd = locked_file.0.try_clone().unwrap();
        assert_matches!(
            std::fs::File::open(&fixture.lock_path).unwrap().try_lock(),
            Err(TryLockError::WouldBlock)
        );
        drop(locked_file);

        assert!(matches!(
            acquire_controlmaster_lock(&fixture.lock_path, Duration::ZERO).await.unwrap(),
            ControlMasterLock::Uncontended(_)
        ));
        drop(duplicated_fd);
    }
}
