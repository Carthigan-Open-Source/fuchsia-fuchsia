// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::error::{GceError, IoContext as _, Result};
use discovery::TargetEvent;
use discovery::gce_watcher::{self, GceInstanceData, GceWatcher};
use ffx_config::EnvironmentContext;
use ffx_config::logging::LogDirHandling;
use ffx_ssh::SshKeyFiles;
use fuchsia_async::{MonotonicInstant, TimeoutExt, Timer};
use futures::StreamExt;
use futures::channel::mpsc;
use std::io::Seek;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// RAII guard for a spawned [`Child`] process that kills the process group and reaps
/// the child process on `Drop` unless explicitly detached via [`ChildGuard::detach`].
struct ChildGuard {
    child: Option<Child>,
    pgid: Option<i32>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        let pgid = i32::try_from(child.id()).ok();
        Self { child: Some(child), pgid }
    }

    fn id(&self) -> u32 {
        self.child.as_ref().map(|c| c.id()).unwrap_or(0)
    }

    /// Checks whether the child process has exited or is no longer valid, reaping its exit status
    /// if available.
    fn has_exited(&mut self) -> bool {
        if let Some(child) = self.child.as_mut() {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => {
                    self.child = None;
                    return true;
                }
                Ok(None) => return false,
            }
        }
        true
    }

    /// Consumes the guard without killing the child process or process group, returning
    /// the underlying [`Child`] so it can continue running in the background.
    fn detach(mut self) -> Option<Child> {
        self.pgid = None;
        self.child.take()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(-pgid),
                Some(nix::sys::signal::Signal::SIGKILL),
            );
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// RAII guard for an active tunnel attempt whose instance state file has been written to disk.
///
/// Unless [`ActiveTunnelGuard::commit`] is called, dropping this guard will:
/// 1. Terminate and reap the spawned tunnel process group (via [`ChildGuard`]).
/// 2. Remove the instance state file from disk (via [`gce_watcher::Instance::stop`]).
struct ActiveTunnelGuard<'a> {
    ctx: &'a EnvironmentContext,
    instance: &'a gce_watcher::Instance,
    child: Option<ChildGuard>,
}

impl<'a> ActiveTunnelGuard<'a> {
    fn new(
        ctx: &'a EnvironmentContext,
        instance: &'a gce_watcher::Instance,
        child: ChildGuard,
        data: &GceInstanceData,
    ) -> Result<Self> {
        instance
            .write(ctx, data)
            .io_context(|| format!("Failed to write GCE instance state for {}", instance.name))?;
        Ok(Self { ctx, instance, child: Some(child) })
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().map_or(0, |c| c.id())
    }

    fn has_exited(&mut self) -> bool {
        self.child.as_mut().map_or(true, |c| c.has_exited())
    }

    fn commit(mut self) -> Option<Child> {
        self.child.take().and_then(|c| c.detach())
    }
}

impl Drop for ActiveTunnelGuard<'_> {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            drop(child);
            let _ = self.instance.stop(self.ctx);
        }
    }
}

fn is_discovered_by_watcher(ctx: &EnvironmentContext, instance_name: &str) -> bool {
    let (tx, mut rx) = mpsc::unbounded();
    let Ok(_watcher) = GceWatcher::from_context(ctx, tx) else {
        return false;
    };
    while let Ok(event) = rx.try_recv() {
        if let TargetEvent::Added(handle) = event {
            if handle.node_name.as_deref() == Some(instance_name) {
                return true;
            }
        }
    }
    false
}

/// Returns advice on how to fix a tunnel failure that retrying cannot resolve, based on what
/// `ssh` wrote to the tunnel log.
fn ssh_failure_remediation(log_content: &str) -> Option<&'static str> {
    if log_content.contains("got stuck at SSO")
        || log_content.contains("login page detected")
        || log_content.contains("try running gcert")
    {
        return Some(
            "The corp SSH relay requires fresh SSO credentials. Run `gcert` and try again.",
        );
    }
    if log_content.contains("IAPAS deny")
        || log_content.contains("You do not have access to the requested resource")
    {
        return Some(
            "The corp SSH relay (BeyondCorp IAP) denied access to this VM (`IAPAS deny`). Grant \
             your account `roles/iap.tunnelResourceAccessor` and `roles/compute.osLogin` on the \
             GCP project (see go/gce-beyondcorp-ssh).",
        );
    }
    if log_content.contains("Could not resolve hostname")
        || log_content.contains("Name or service not known")
    {
        return Some(
            "The VM's `*.internal.gcpnode.com` address could not be resolved. Add a \
             `Host *.internal.gcpnode.com` entry using `corp-ssh-helper` as its `ProxyCommand` to \
             your `~/.ssh/config`.",
        );
    }
    if log_content.contains("Permission denied (publickey")
        || log_content.contains("Too many authentication failures")
    {
        return Some(
            "The VM rejected the SSH key. Check the configured keys with \
             `ffx config check-ssh-keys`; if they changed since the VM was created, recreate it \
             with `ffx gce stop <name>` followed by `ffx gce start`.",
        );
    }
    if log_content.contains("gcloud: not found")
        || log_content.contains("gcloud: No such file or directory")
        || (log_content.contains("start-iap-tunnel")
            && log_content.contains("No such file or directory"))
    {
        return Some(
            "The `gcloud` binary required for Cloud IAP SSH tunneling could not be executed. \
             Ensure `gcloud` is on PATH or configure `ffx config set gce.iap_gcloud_binary <path>`.",
        );
    }
    if log_content.contains("ERROR: (gcloud.compute.start-iap-tunnel)")
        && (log_content.contains("Permission denied")
            || log_content.contains("not authorized")
            || log_content.contains("403"))
    {
        return Some(
            "Cloud IAP denied access to the GCE instance. Ensure the active account has \
             `roles/iap.tunnelResourceAccessor` and the IAP API (`iap.googleapis.com`) is enabled.",
        );
    }
    None
}

/// Reads the tunnel log, failing fast with advice if it reports a permanent error.
fn read_tunnel_log(log_path: &std::path::Path) -> Result<String> {
    let log_content = std::fs::read_to_string(log_path).unwrap_or_default();
    if let Some(remediation) = ssh_failure_remediation(&log_content) {
        return Err(GceError::SshUnrecoverable { remediation });
    }
    Ok(log_content)
}

/// Probes `127.0.0.1:<port>` while rejecting Linux TCP simultaneous-open self-connections where
/// the ephemeral client port matches `<port>`.
fn is_local_port_listening(port: u16) -> bool {
    let Ok(stream) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    match (stream.local_addr(), stream.peer_addr()) {
        (Ok(local), Ok(peer)) => local != peer,
        _ => true,
    }
}

/// Returns `true` if a `/proc/net/tcp` or `/proc/net/tcp6` hex IP address can accept connections
/// to `127.0.0.1` (`127.0.0.1`, `0.0.0.0`, dual-stack `::`, or IPv4-mapped `::ffff:127.0.0.1`).
#[cfg(target_os = "linux")]
fn proc_hex_addr_serves_ipv4_loopback(ip_hex: &str) -> bool {
    match ip_hex.len() {
        8 => {
            let Ok(word) = u32::from_str_radix(ip_hex, 16) else { return false };
            let ip = std::net::Ipv4Addr::from(word.to_ne_bytes());
            ip == std::net::Ipv4Addr::LOCALHOST || ip == std::net::Ipv4Addr::UNSPECIFIED
        }
        32 => {
            let mut octets = [0u8; 16];
            for (i, chunk) in ip_hex.as_bytes().chunks_exact(8).enumerate() {
                let Ok(s) = std::str::from_utf8(chunk) else { return false };
                let Ok(word) = u32::from_str_radix(s, 16) else { return false };
                octets[i * 4..(i + 1) * 4].copy_from_slice(&word.to_ne_bytes());
            }
            let ip = std::net::Ipv6Addr::from(octets);
            ip == std::net::Ipv6Addr::UNSPECIFIED
                || ip.to_ipv4_mapped() == Some(std::net::Ipv4Addr::LOCALHOST)
        }
        _ => false,
    }
}

/// Parses `/proc/net/tcp` or `/proc/net/tcp6` contents and returns socket inodes in `TCP_LISTEN`
/// (`0A`) state bound to an address capable of serving `127.0.0.1:<port>`.
#[cfg(target_os = "linux")]
fn parse_listening_socket_inodes(proc_net_tcp: &str, port: u16) -> Vec<String> {
    let mut inodes = Vec::new();
    for line in proc_net_tcp.lines().skip(1) {
        let mut fields = line.split_whitespace();
        let Some(_sl) = fields.next() else { continue };
        let Some(local_addr) = fields.next() else { continue };
        let Some(_rem_addr) = fields.next() else { continue };
        let Some(state) = fields.next() else { continue };
        if state != "0A" {
            continue;
        }
        let Some((ip_hex, port_hex)) = local_addr.rsplit_once(':') else { continue };
        if u16::from_str_radix(port_hex, 16).ok() != Some(port)
            || !proc_hex_addr_serves_ipv4_loopback(ip_hex)
        {
            continue;
        }
        // Columns after `st` (index 3): tx_queue:rx_queue (4), tr:tm->when (5), retrnsmt (6),
        // uid (7), timeout (8), inode (9).
        if let Some(inode) = fields.nth(5) {
            if inode != "0" {
                inodes.push(format!("socket:[{inode}]"));
            }
        }
    }
    inodes
}

/// Returns `Some(true)` if any process in process group `pgid` owns a listening TCP socket on
/// `port`, `Some(false)` if `/proc` is readable and no process in `pgid` owns one, or `None` if
/// `/proc/net/tcp*` cannot be inspected.
#[cfg(target_os = "linux")]
fn proc_pgid_owns_listening_port(pgid: u32, port: u16) -> Option<bool> {
    if pgid == 0 {
        return Some(false);
    }
    let mut read_any_table = false;
    let mut target_sockets = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        if let Ok(contents) = std::fs::read_to_string(table) {
            read_any_table = true;
            target_sockets.extend(parse_listening_socket_inodes(&contents, port));
        }
    }
    if !read_any_table {
        return None;
    }
    if target_sockets.is_empty() {
        return Some(false);
    }

    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(pid_str) = file_name.to_str() else { continue };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let proc_dir = entry.path();
        let Ok(stat) = std::fs::read_to_string(proc_dir.join("stat")) else { continue };
        let Some((_, after_comm)) = stat.rsplit_once(')') else { continue };
        // Fields after `)`: state (0), ppid (1), pgrp (2).
        let Some(pgrp) = after_comm.split_whitespace().nth(2).and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if pgrp != pgid {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(proc_dir.join("fd")) else { continue };
        for fd_entry in fds.flatten() {
            if let Ok(target) = std::fs::read_link(fd_entry.path()) {
                if let Some(target_str) = target.to_str() {
                    if target_sockets.iter().any(|sock| sock == target_str) {
                        return Some(true);
                    }
                }
            }
        }
    }
    Some(false)
}

/// Checks whether the tunnel process group `pgid` is actively listening on `127.0.0.1:<port>`.
///
/// Verifying socket ownership before connecting prevents races where an unrelated process reuses
/// the ephemeral port between `pick_unused_port()` and `ssh` binding it.
fn is_tunnel_port_ready(pgid: u32, port: u16) -> bool {
    #[cfg(target_os = "linux")]
    if proc_pgid_owns_listening_port(pgid, port) == Some(false) {
        return false;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = pgid;
    is_local_port_listening(port)
}

/// Maximum number of SSH connection attempts before giving up.
const MAX_TUNNEL_ATTEMPTS: usize = 8;

/// Delay between successive SSH connection attempts.
const RETRY_DELAY: Duration = Duration::from_secs(3);

/// Interval between local port connection checks.
const PORT_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Extra headroom (in seconds) added to the supervisor failure cycle when computing the local
/// port-check poll budget so a failing `ssh` can flush its error log before the process group is
/// killed.
const PORT_CHECK_HEADROOM_SECS: u32 = 11;

/// Timeout waiting for [`GceWatcher`] to report the newly added instance target handle.
const WATCHER_TIMEOUT: Duration = Duration::from_secs(5);

/// Grace period after discovery before declaring the tunnel healthy.
///
/// [`GceWatcher`] reports the target as soon as the state file appears, which can happen before
/// `ssh` finishes negotiating reverse port forwarding with the VM. Waiting lets an
/// `ExitOnForwardFailure` teardown be observed instead of reported as success.
const TUNNEL_SETTLE_DELAY: Duration = Duration::from_millis(500);

/// Default TCP port used by the Fuchsia package repository server (`8083`).
const DEFAULT_REPO_PORT: u16 = 8083;

/// Config key selecting the SSH tunnel transport mode (`"direct"` or `"iap"`).
pub const GCE_SSH_TUNNEL_MODE_KEY: &str = "gce.ssh_tunnel_mode";

/// Config key overriding the `gcloud` executable used for Cloud IAP SSH tunnels.
pub const GCE_IAP_GCLOUD_BINARY_KEY: &str = "gce.iap_gcloud_binary";

/// Default `gcloud` executable name used when `gce.iap_gcloud_binary` is unset or empty.
pub const DEFAULT_IAP_GCLOUD_BINARY: &str = "gcloud";

/// How long `ssh` waits for the VM to accept a TCP connection before failing an attempt in direct
/// mode.
///
/// A freshly created VM drops connections for tens of seconds while Zircon boots. Without a
/// bound, `ssh` blocks in `connect()` and is killed before it can report anything.
const SSH_CONNECT_TIMEOUT_SECS: u32 = 5;

/// How long `ssh` waits for connection establishment in Cloud IAP mode.
///
/// Cloud IAP launches `gcloud compute start-iap-tunnel` via `ProxyCommand`, which needs extra
/// headroom for CLI startup and WebSocket handshake.
const IAP_SSH_CONNECT_TIMEOUT_SECS: u32 = 20;

/// Minimum duration of an `ssh` session for the supervisor to treat it as an established tunnel
/// that ended (for example, because the guest rebooted) rather than as a failed connection.
const SUPERVISOR_ESTABLISHED_SECS: u32 = 30;

/// Number of consecutive short-lived `ssh` sessions after which the supervisor gives up.
const SUPERVISOR_MAX_FAILURES: u32 = 3;

/// Delay (in seconds) the supervisor sleeps between consecutive `ssh` reconnect attempts.
const SUPERVISOR_RETRY_SLEEP_SECS: u32 = 2;

/// How long an interactive SSH serial session (when `follow == false`) waits for new output
/// after receiving the initial buffered serial console data before closing the connection.
const SSH_SERIAL_IDLE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Maximum time to wait for initial output from the SSH serial console when `follow == false`.
const SSH_SERIAL_INITIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Transport mode used to establish the local background SSH tunnel to a GCE VM.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SshTunnelMode {
    /// Connect to the VM's `*.internal.gcpnode.com` hostname using the user's SSH configuration.
    #[default]
    Direct,
    /// Tunnel SSH over Google Cloud Identity-Aware Proxy (IAP) via `gcloud compute
    /// start-iap-tunnel` as an OpenSSH `ProxyCommand`.
    Iap,
}

impl SshTunnelMode {
    /// Parses a `gce.ssh_tunnel_mode` setting value.
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "direct" => Ok(Self::Direct),
            "iap" => Ok(Self::Iap),
            _ => Err(GceError::InvalidConfig {
                key: GCE_SSH_TUNNEL_MODE_KEY,
                value: value.to_string(),
                expected: "\"direct\" or \"iap\"",
            }),
        }
    }

    /// Returns the OpenSSH `ConnectTimeout` in seconds for this tunnel mode.
    const fn connect_timeout_secs(self) -> u32 {
        match self {
            Self::Direct => SSH_CONNECT_TIMEOUT_SECS,
            Self::Iap => IAP_SSH_CONNECT_TIMEOUT_SECS,
        }
    }

    /// Returns the worst-case duration (in seconds) of one supervisor failure cycle
    /// (`SUPERVISOR_MAX_FAILURES` timed-out attempts separated by `SUPERVISOR_RETRY_SLEEP_SECS`).
    const fn supervisor_retry_cycle_secs(self) -> u32 {
        self.connect_timeout_secs() * SUPERVISOR_MAX_FAILURES
            + SUPERVISOR_RETRY_SLEEP_SECS * (SUPERVISOR_MAX_FAILURES - 1)
    }

    /// Returns the maximum number of [`PORT_CHECK_INTERVAL`] polls checking whether the local
    /// tunnel port is accepting connections.
    ///
    /// Scales with [`Self::connect_timeout_secs`] so the poll budget always outlasts the
    /// supervisor's own reconnection attempts (30s / 300 polls in direct mode; 75s / 750 polls in
    /// IAP mode), letting a failing `ssh` write its error to the log before the process group is
    /// killed.
    const fn max_port_check_polls(self) -> usize {
        let budget_ms =
            (self.supervisor_retry_cycle_secs() + PORT_CHECK_HEADROOM_SECS) as u128 * 1000;
        (budget_ms / PORT_CHECK_INTERVAL.as_millis()) as usize
    }
}

/// Resolves the configured [`SshTunnelMode`] from `gce.ssh_tunnel_mode`, defaulting to
/// [`SshTunnelMode::Direct`].
pub fn resolve_ssh_tunnel_mode(context: &EnvironmentContext) -> Result<SshTunnelMode> {
    match crate::context::resolve_config_string(context, None, GCE_SSH_TUNNEL_MODE_KEY) {
        Some(value) => SshTunnelMode::parse(&value),
        None => Ok(SshTunnelMode::Direct),
    }
}

/// Resolves the `gcloud` executable path from `gce.iap_gcloud_binary`, defaulting to `"gcloud"`.
pub fn resolve_iap_gcloud_binary(context: &EnvironmentContext) -> PathBuf {
    crate::context::resolve_config_string(context, None, GCE_IAP_GCLOUD_BINARY_KEY)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_IAP_GCLOUD_BINARY))
}

/// Configuration options for establishing a local background SSH tunnel to a GCE instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GceTunnelConfig {
    pub project: String,
    pub zone: String,
    pub instance_name: String,
    pub private_key: Option<PathBuf>,
    pub reverse_ports: Vec<u16>,
    pub serial_number: Option<String>,
    pub enable_nested_virtualization: Option<bool>,
    pub ssh_binary: PathBuf,
    pub tunnel_mode: SshTunnelMode,
    pub iap_gcloud_binary: PathBuf,
}

impl GceTunnelConfig {
    /// Creates a new tunnel configuration with reverse forwarding for the package repository server
    /// configured in `ctx` (or defaulting to port `8083`) and SSH transport settings from `ctx`.
    pub fn new(
        ctx: &EnvironmentContext,
        project: impl Into<String>,
        zone: impl Into<String>,
        instance_name: impl Into<String>,
    ) -> Result<Self> {
        let reverse_ports = pkg::config::repository_listen_addr(ctx)
            .map_err(|e| {
                GceError::dependency("Failed to read the package repository listen address", e)
            })?
            .map(|addr| vec![addr.port()])
            .unwrap_or_else(|| vec![DEFAULT_REPO_PORT]);
        let tunnel_mode = resolve_ssh_tunnel_mode(ctx)?;
        let iap_gcloud_binary = resolve_iap_gcloud_binary(ctx);
        Ok(Self {
            project: project.into(),
            zone: zone.into(),
            instance_name: instance_name.into(),
            private_key: None,
            reverse_ports,
            serial_number: None,
            enable_nested_virtualization: None,
            ssh_binary: PathBuf::from("ssh"),
            tunnel_mode,
            iap_gcloud_binary,
        })
    }

    /// Overrides the SSH private key path used to authenticate.
    pub fn with_private_key(mut self, private_key: impl Into<PathBuf>) -> Self {
        self.private_key = Some(private_key.into());
        self
    }

    /// Sets the list of reverse forwarded TCP ports (`-R <port>:localhost:<port>`).
    pub fn with_reverse_ports(mut self, reverse_ports: Vec<u16>) -> Self {
        self.reverse_ports = reverse_ports;
        self
    }

    /// Sets the instance serial number (`GC-...`) to record in the discovery target handle.
    pub fn with_serial_number(mut self, serial_number: impl Into<String>) -> Self {
        self.serial_number = Some(serial_number.into());
        self
    }

    /// Records whether nested virtualization is enabled on the GCE instance in local discovery
    /// metadata.
    pub fn with_enable_nested_virtualization(mut self, enable_nested_virtualization: bool) -> Self {
        self.enable_nested_virtualization = Some(enable_nested_virtualization);
        self
    }

    /// Overrides the SSH executable path (defaults to `"ssh"`).
    pub fn with_ssh_binary(mut self, ssh_binary: impl Into<PathBuf>) -> Self {
        self.ssh_binary = ssh_binary.into();
        self
    }

    /// Overrides the SSH tunnel transport mode (defaults to `gce.ssh_tunnel_mode`, or `Direct`).
    pub fn with_tunnel_mode(mut self, tunnel_mode: SshTunnelMode) -> Self {
        self.tunnel_mode = tunnel_mode;
        self
    }

    /// Overrides the `gcloud` executable path used for Cloud IAP tunnels (defaults to
    /// `gce.iap_gcloud_binary`, or `"gcloud"`).
    pub fn with_iap_gcloud_binary(mut self, iap_gcloud_binary: impl Into<PathBuf>) -> Self {
        self.iap_gcloud_binary = iap_gcloud_binary.into();
        self
    }
}

/// Helper for managing a local background TCP forwarding tunnel to a GCE instance.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GceTunnel;

impl GceTunnel {
    /// Starts a background SSH port forwarding tunnel process to GCE VM port 22 and waits for it
    /// to bind a local port and be discovered by [`GceWatcher`].
    ///
    /// By default, sets up reverse port forwarding for the package repository port configured in
    /// `ctx`.
    pub async fn start_tunnel(
        ctx: &EnvironmentContext,
        project: &str,
        zone: &str,
        instance_name: &str,
    ) -> Result<GceInstanceData> {
        let config = GceTunnelConfig::new(ctx, project, zone, instance_name)?;
        Self::start_tunnel_with_config(ctx, config).await
    }

    /// Starts a background SSH port forwarding tunnel process using the provided
    /// [`GceTunnelConfig`], writes the instance state file, and waits for [`GceWatcher`] to
    /// discover the target.
    pub async fn start_tunnel_with_config(
        ctx: &EnvironmentContext,
        config: GceTunnelConfig,
    ) -> Result<GceInstanceData> {
        let instance =
            gce_watcher::Instance::new(&config.project, &config.zone, &config.instance_name)?;

        match instance.read(ctx) {
            Ok(Some(mut data)) => {
                let config_satisfied =
                    config.reverse_ports.iter().all(|p| data.reverse_ports.contains(p))
                        && (config.serial_number.is_none()
                            || data.serial_number == config.serial_number);
                if config_satisfied
                    && data.is_running()
                    && is_tunnel_port_ready(data.pid, data.ssh_port)
                    && is_discovered_by_watcher(ctx, &instance.name)
                {
                    if let Some(enabled) = config.enable_nested_virtualization {
                        if data.enable_nested_virtualization != Some(enabled) {
                            data.enable_nested_virtualization = Some(enabled);
                            instance.write(ctx, &data).io_context(|| {
                                format!("Failed to update GCE instance state for {}", instance.name)
                            })?;
                        }
                    }
                    log::info!(
                        "Reusing active GCE SSH tunnel for {} (pid {}, port {})",
                        instance.name,
                        data.pid,
                        data.ssh_port
                    );
                    return Ok(data);
                }
                log::info!(
                    "Cleaning up stale GCE SSH tunnel state for {} (pid {}, port {})",
                    instance.name,
                    data.pid,
                    data.ssh_port
                );
                if let Err(e) = instance.stop(ctx) {
                    log::warn!("Failed to clean up stale GCE tunnel for {}: {e}", instance.name);
                }
            }
            Ok(None) => {}
            Err(e) => {
                log::warn!(
                    "Cleaning up unreadable GCE instance state file for {}: {e}",
                    instance.name
                );
                let _ = instance.stop(ctx);
            }
        }

        let private_key = match &config.private_key {
            Some(key) => key.clone(),
            None => load_ssh_keys(ctx)?.private_key,
        };

        let log_filename = PathBuf::from(format!("gce_{}.log", instance.to_file_stem()));
        let (mut log_file, log_file_path) = ffx_config::logging::log_file_with_info(
            ctx,
            &log_filename,
            LogDirHandling::WithDirWithRotate,
        )
        .map_err(|e| GceError::dependency("Failed to open the GCE tunnel log", e))?;

        let mut last_err = String::new();

        for attempt in 0..MAX_TUNNEL_ATTEMPTS {
            if attempt > 0 {
                Timer::new(RETRY_DELAY).await;
            }
            // Truncate any stale error text from a prior run or failed attempt before spawning so
            // the fail-fast `read_tunnel_log` check in the poll loop only inspects the current
            // attempt.
            let _ = log_file.set_len(0);
            let _ = log_file.seek(std::io::SeekFrom::Start(0));

            let (tx, mut rx) = mpsc::unbounded();
            let _watcher = GceWatcher::from_context(ctx, tx)
                .map_err(|e| GceError::dependency("Failed to initialize GceWatcher", e))?;

            let port = port_picker::pick_unused_port().ok_or(GceError::NoAvailablePort)?;

            let stdout_log = log_file
                .try_clone()
                .io_context(|| "Failed to clone log file handle".to_string())?;
            let stderr_log = log_file
                .try_clone()
                .io_context(|| "Failed to clone log file handle".to_string())?;

            let ssh_args = build_ssh_args(&config, &instance, port, &private_key);

            // Wrap `ssh` in a small shell reconnect loop so that the background tunnel survives
            // guest VM reboots (such as during `fx ota` or `ffx target reboot`). When the Fuchsia
            // guest reboots, its `sshd` closes the connection and `ssh` exits with code 255.
            // Without this supervisor loop, `data.pid` would terminate on reboot, causing
            // `GceWatcher` to drop the target and `127.0.0.1:<port>` to stop listening when the
            // VM comes back up. Sessions shorter than `SUPERVISOR_ESTABLISHED_SECS` count as
            // failures rather than reboots, and a burst of them exits with the `ssh` status so
            // connection and authentication errors reach the caller instead of looping forever.
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c")
                .arg(format!(
                    "trap 'kill 0 2>/dev/null; exit 0' TERM INT; failures=0; while true; do \
                     start=$(date +%s); \"$@\"; rc=$?; \
                     if [ $(($(date +%s) - start)) -ge {SUPERVISOR_ESTABLISHED_SECS} ]; then \
                     failures=0; else failures=$((failures + 1)); \
                     if [ $failures -ge {SUPERVISOR_MAX_FAILURES} ]; then exit $rc; fi; fi; \
                     sleep {SUPERVISOR_RETRY_SLEEP_SECS}; done"
                ))
                .arg("gce-tunnel-supervisor")
                .arg(&config.ssh_binary)
                .args(&ssh_args)
                .stdin(Stdio::null())
                .stdout(Stdio::from(stdout_log))
                .stderr(Stdio::from(stderr_log))
                .process_group(0);

            let mut child = match cmd.spawn() {
                Ok(c) => ChildGuard::new(c),
                Err(e) => {
                    last_err = format!("Failed to spawn SSH tunnel: {e}");
                    log::warn!(
                        "GCE SSH tunnel attempt {}/{} for {} failed: {}",
                        attempt + 1,
                        MAX_TUNNEL_ATTEMPTS,
                        instance.name,
                        last_err
                    );
                    continue;
                }
            };

            let mut port_open = false;
            let max_polls = config.tunnel_mode.max_port_check_polls();
            for _ in 0..max_polls {
                if child.has_exited() {
                    break;
                }

                if is_tunnel_port_ready(child.id(), port) {
                    port_open = true;
                    break;
                }
                // Fail fast on unrecoverable SSH errors instead of polling an unbound port
                // across all supervisor retries.
                read_tunnel_log(&log_file_path)?;
                Timer::new(PORT_CHECK_INTERVAL).await;
            }

            if !port_open {
                drop(child);
                last_err = read_tunnel_log(&log_file_path)?;
                log::warn!(
                    "GCE SSH tunnel attempt {}/{} for {} failed to bind port {}: {}",
                    attempt + 1,
                    MAX_TUNNEL_ATTEMPTS,
                    instance.name,
                    port,
                    last_err.trim()
                );
                continue;
            }

            let data = GceInstanceData {
                instance_name: instance.name.clone(),
                project: instance.project.clone(),
                zone: instance.zone.clone(),
                pid: child.id(),
                ssh_port: port,
                reverse_ports: config.reverse_ports.clone(),
                serial_number: config.serial_number.clone(),
                enable_nested_virtualization: config.enable_nested_virtualization,
            };

            let mut tunnel_guard = ActiveTunnelGuard::new(ctx, &instance, child, &data)?;

            // Wait for GceWatcher to observe and emit TargetEvent::Added for the new instance,
            // while monitoring the child process in case it exits prematurely.
            let mut confirmed = false;
            let deadline = MonotonicInstant::now() + WATCHER_TIMEOUT;
            while MonotonicInstant::now() < deadline {
                if tunnel_guard.has_exited() {
                    break;
                }
                let step_deadline =
                    std::cmp::min(deadline, MonotonicInstant::now() + PORT_CHECK_INTERVAL);
                if let Some(TargetEvent::Added(handle)) =
                    rx.next().on_timeout(step_deadline, || None).await
                {
                    if handle.node_name.as_deref() == Some(&instance.name) {
                        log::debug!("GceWatcher confirmed target handle for {}", instance.name);
                        confirmed = true;
                        break;
                    }
                }
            }

            // Reverse port forwarding is negotiated with the VM after the local port is bound and
            // after the state file that GceWatcher observes is written, so let the tunnel settle
            // before declaring it healthy.
            Timer::new(TUNNEL_SETTLE_DELAY).await;

            if !confirmed
                || tunnel_guard.has_exited()
                || !is_tunnel_port_ready(tunnel_guard.pid(), port)
            {
                drop(tunnel_guard);
                let log_err = read_tunnel_log(&log_file_path)?;
                let err_detail = log_err.trim();
                last_err = if !confirmed {
                    if err_detail.is_empty() {
                        format!("Timed out waiting for GceWatcher to discover {}", instance.name)
                    } else {
                        format!("SSH tunnel exited before GceWatcher discovery: {err_detail}")
                    }
                } else if err_detail.is_empty() {
                    format!(
                        "SSH tunnel for {} exited unexpectedly after binding port",
                        instance.name
                    )
                } else {
                    format!(
                        "SSH tunnel for {} exited unexpectedly after binding port: {err_detail}",
                        instance.name
                    )
                };
                log::warn!(
                    "GCE SSH tunnel attempt {}/{} for {} failed: {}",
                    attempt + 1,
                    MAX_TUNNEL_ATTEMPTS,
                    instance.name,
                    last_err
                );
                continue;
            }

            let _ = tunnel_guard.commit();
            return Ok(data);
        }

        let err_detail = last_err.trim();
        let detail = if err_detail.is_empty() {
            format!("see log at {}", log_file_path.display())
        } else {
            err_detail.to_string()
        };
        Err(GceError::TunnelFailed { attempts: MAX_TUNNEL_ATTEMPTS, detail })
    }

    /// Stops the tunnel process associated with an instance if running and removes its state file.
    pub fn stop_tunnel(
        ctx: &EnvironmentContext,
        project: &str,
        zone: &str,
        instance_name: &str,
    ) -> Result<()> {
        let instance = gce_watcher::Instance::new(project, zone, instance_name)?;
        instance.stop(ctx).io_context(|| format!("Failed to stop GCE tunnel for {}", instance.name))
    }

    /// Streams serial port output from `instance_name` over the GCE interactive SSH serial console
    /// gateway (`<region>-ssh-serialport.googleapis.com:9600`).
    ///
    /// This is used as a fallback when `instances.getSerialPortOutput` returns `403 Forbidden`
    /// (for example, on `google.com` projects where REST `getSerialPortOutput` requires JVS
    /// breakglass justification while interactive SSH serial console access is permitted for
    /// instance admins).
    pub async fn stream_ssh_serial<W: std::io::Write>(
        ctx: &EnvironmentContext,
        project: &str,
        zone: &str,
        instance_name: &str,
        port: u32,
        follow: bool,
        writer: &mut W,
    ) -> Result<()> {
        Self::stream_ssh_serial_with_binary(
            ctx,
            project,
            zone,
            instance_name,
            port,
            follow,
            std::path::Path::new("ssh"),
            writer,
        )
        .await
    }

    /// Streams serial port output over the GCE SSH serial console gateway using `ssh_binary`.
    pub async fn stream_ssh_serial_with_binary<W: std::io::Write>(
        ctx: &EnvironmentContext,
        project: &str,
        zone: &str,
        instance_name: &str,
        port: u32,
        follow: bool,
        ssh_binary: &std::path::Path,
        writer: &mut W,
    ) -> Result<()> {
        use futures::FutureExt as _;
        use tokio::io::AsyncReadExt as _;

        let instance = gce_watcher::Instance::new(project, zone, instance_name)?;
        let private_key = load_ssh_keys(ctx)?.private_key;
        let args =
            ssh_serial_args(&instance.project, &instance.zone, &instance.name, port, &private_key);

        let mut cmd = Command::new(ssh_binary);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);

        let mut child = cmd
            .spawn()
            .io_context(|| format!("Failed to spawn SSH serial console for {}", instance.name))?;
        let mut stdout = child
            .stdout
            .take()
            .map(tokio::process::ChildStdout::from_std)
            .transpose()
            .io_context(|| "Failed to register async SSH serial stdout".to_string())?;
        let mut stderr = child
            .stderr
            .take()
            .map(tokio::process::ChildStderr::from_std)
            .transpose()
            .io_context(|| "Failed to register async SSH serial stderr".to_string())?;
        let _guard = ChildGuard::new(child);

        let mut buf = [0u8; 4096];
        let mut received_any = false;
        if let Some(ref mut stdout) = stdout {
            loop {
                let read_res = if follow {
                    Some(stdout.read(&mut buf).await)
                } else {
                    let timeout = if received_any {
                        SSH_SERIAL_IDLE_TIMEOUT
                    } else {
                        SSH_SERIAL_INITIAL_TIMEOUT
                    };
                    stdout
                        .read(&mut buf)
                        .map(Some)
                        .on_timeout(MonotonicInstant::now() + timeout, || None)
                        .await
                };

                match read_res {
                    Some(Ok(0)) => {
                        if !received_any {
                            if let Some(ref mut stderr) = stderr {
                                let mut stderr_out = String::new();
                                let _ = stderr.read_to_string(&mut stderr_out).await;
                                let trimmed = stderr_out.trim();
                                if !trimmed.is_empty() {
                                    if let Some(remediation) = ssh_failure_remediation(trimmed) {
                                        return Err(GceError::SshUnrecoverable { remediation });
                                    }
                                    return Err(GceError::TunnelFailed {
                                        attempts: 1,
                                        detail: trimmed.to_string(),
                                    });
                                }
                            }
                        }
                        break;
                    }
                    Some(Ok(n)) => {
                        received_any = true;
                        writer
                            .write_all(&buf[..n])
                            .io_context(|| "Failed to write SSH serial output".to_string())?;
                        writer
                            .flush()
                            .io_context(|| "Failed to flush SSH serial output".to_string())?;
                    }
                    Some(Err(e)) => {
                        return Err(e)
                            .io_context(|| "Failed to read SSH serial output".to_string());
                    }
                    None => break,
                }
            }
        }

        Ok(())
    }
}

/// Builds the `ssh` CLI arguments for a background tunnel according to [`GceTunnelConfig::tunnel_mode`].
fn build_ssh_args(
    config: &GceTunnelConfig,
    instance: &gce_watcher::Instance,
    local_port: u16,
    private_key: &std::path::Path,
) -> Vec<String> {
    let mut args = vec!["-N".to_string(), "-L".to_string(), format!("{local_port}:localhost:22")];
    for &rport in &config.reverse_ports {
        args.push("-R".to_string());
        args.push(format!("{rport}:localhost:{rport}"));
    }

    let connect_timeout = config.tunnel_mode.connect_timeout_secs();

    args.extend([
        "-i".to_string(),
        private_key.to_string_lossy().into_owned(),
        "-o".to_string(),
        "ControlMaster=no".to_string(),
        "-o".to_string(),
        "ControlPath=none".to_string(),
        "-o".to_string(),
        "StrictHostKeyChecking=no".to_string(),
        "-o".to_string(),
        "UserKnownHostsFile=/dev/null".to_string(),
        "-o".to_string(),
        "ExitOnForwardFailure=yes".to_string(),
        "-o".to_string(),
        format!("ConnectTimeout={connect_timeout}"),
        "-o".to_string(),
        "ServerAliveInterval=5".to_string(),
        "-o".to_string(),
        "ServerAliveCountMax=3".to_string(),
    ]);

    match config.tunnel_mode {
        SshTunnelMode::Direct => {
            args.push(format!(
                "nic0.{}.{}.c.{}.internal.gcpnode.com",
                instance.name, instance.zone, instance.project
            ));
        }
        SshTunnelMode::Iap => {
            let proxy_cmd = build_iap_proxy_command(&config.iap_gcloud_binary, instance);
            args.push("-o".to_string());
            args.push(format!("ProxyCommand={proxy_cmd}"));
            args.push(format!("fuchsia@{}", instance.name));
        }
    }

    args
}

/// Builds the OpenSSH `ProxyCommand` string that tunnels SSH over Cloud IAP via `gcloud`.
fn build_iap_proxy_command(
    gcloud_binary: &std::path::Path,
    instance: &gce_watcher::Instance,
) -> String {
    let raw_bin = gcloud_binary.to_string_lossy();
    let trimmed = raw_bin.trim();
    let bin = if trimmed.is_empty() { DEFAULT_IAP_GCLOUD_BINARY } else { trimmed };
    let quoted_bin = shell_quote_if_needed(bin);
    format!(
        "{quoted_bin} compute start-iap-tunnel {} %p --project={} --zone={} \
         --listen-on-stdin --quiet",
        instance.name, instance.project, instance.zone
    )
}

/// Wraps `value` in POSIX single quotes if it contains characters that could be interpreted by
/// `/bin/sh` when OpenSSH executes `ProxyCommand`.
fn shell_quote_if_needed(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+' | b':' | b'@')
        })
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// Builds the `ssh` CLI arguments to connect to the GCE interactive serial console gateway.
fn ssh_serial_args(
    project: &str,
    zone: &str,
    instance_name: &str,
    port: u32,
    private_key: &std::path::Path,
) -> Vec<String> {
    let endpoint = crate::context::get_serial_endpoint(zone);
    let (host, ssh_port) = endpoint.rsplit_once(':').unwrap_or((&endpoint, "9600"));
    let target = format!("{project}.{zone}.{instance_name}.fuchsia.port={port}@{host}");
    vec![
        "-T".to_string(),
        "-p".to_string(),
        ssh_port.to_string(),
        "-i".to_string(),
        private_key.to_string_lossy().into_owned(),
        "-o".to_string(),
        "StrictHostKeyChecking=no".to_string(),
        "-o".to_string(),
        "UserKnownHostsFile=/dev/null".to_string(),
        "-o".to_string(),
        format!("ConnectTimeout={SSH_CONNECT_TIMEOUT_SECS}"),
        "-o".to_string(),
        "LogLevel=ERROR".to_string(),
        target,
    ]
}

/// Loads the configured FFX SSH key files, creating them if they do not exist yet.
fn load_ssh_keys(ctx: &EnvironmentContext) -> Result<SshKeyFiles> {
    let ssh_keys = SshKeyFiles::load(ctx)
        .map_err(|e| GceError::dependency("Failed to load SSH key configuration", e))?;
    ssh_keys
        .create_keys_if_needed(false)
        .map_err(|e| GceError::dependency("Failed to create SSH keys if needed", e))?;
    Ok(ssh_keys)
}

/// Reads public key content from FFX SSH key configuration (`SshKeyFiles`).
/// Returns a list of public keys from the configured `authorized_keys` file.
pub fn read_gce_ssh_pubkeys(ctx: &EnvironmentContext) -> Result<Vec<String>> {
    let ssh_keys = load_ssh_keys(ctx)?;
    let content = std::fs::read_to_string(&ssh_keys.authorized_keys)
        .io_context(|| format!("Failed to read {}", ssh_keys.authorized_keys.display()))?;
    Ok(content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(ToString::to_string)
        .collect())
}

/// Reads the first available public key content from FFX SSH key configuration (`SshKeyFiles`).
pub fn read_gce_ssh_pubkey(ctx: &EnvironmentContext) -> Result<Option<String>> {
    Ok(read_gce_ssh_pubkeys(ctx)?.into_iter().next())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffx_process::is_pid_running;

    /// Writes an executable mock script from a short-lived child process so the multithreaded test
    /// runner never opens `path` for writing. Otherwise a sibling test thread calling `fork()` can
    /// briefly inherit the writable FD and cause `execve()` to fail with `ETXTBSY`.
    fn write_mock_executable(path: &std::path::Path, script: &str) {
        use std::io::Write as _;

        let mut child = Command::new("/usr/bin/python3")
            .args([
                "-c",
                "import os, pathlib, sys; p = pathlib.Path(sys.argv[1]); p.write_bytes(sys.stdin.buffer.read()); os.chmod(p, 0o755)",
            ])
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn helper to write mock executable");
        {
            let mut stdin = child.stdin.take().expect("helper stdin");
            stdin.write_all(script.as_bytes()).expect("write mock script bytes to helper stdin");
        }
        let output = child.wait_with_output().expect("wait for mock script writer");
        assert!(
            output.status.success(),
            "failed to write mock executable {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[fuchsia::test]
    async fn test_tunnel_config_uses_repository_listen_addr() {
        let env = ffx_config::test_env()
            .runtime_config("repository.server.listen", "127.0.0.1:9090")
            .build()
            .expect("test env");
        let config =
            GceTunnelConfig::new(&env.context, "my-project", "us-central1-a", "test-vm").unwrap();
        assert_eq!(config.reverse_ports, vec![9090]);
        assert_eq!(config.ssh_binary, PathBuf::from("ssh"));
    }

    #[fuchsia::test]
    async fn test_child_guard_kills_on_drop_and_preserves_on_detach() {
        let child = Command::new("/bin/sleep").arg("60").spawn().expect("spawn sleep");
        let pid = child.id();
        assert!(is_pid_running(pid));
        {
            let _guard = ChildGuard::new(child);
        }
        assert!(!is_pid_running(pid));

        let child2 = Command::new("/bin/sleep").arg("60").spawn().expect("spawn sleep 2");
        let pid2 = child2.id();
        let detached = {
            let guard2 = ChildGuard::new(child2);
            guard2.detach()
        };
        assert!(is_pid_running(pid2));
        if let Some(mut child) = detached {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(!is_pid_running(pid2));
    }

    #[fuchsia::test]
    async fn test_read_gce_ssh_pubkeys_from_config() {
        let temp = tempfile::tempdir().expect("temp dir");
        let auth_keys_path = temp.path().join("authorized_keys");
        let priv_key_path = temp.path().join("private_key");
        std::fs::write(
            &auth_keys_path,
            "# comment\nssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI test@fuchsia\n",
        )
        .expect("write auth keys");

        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::SSH_PUB_KEY, auth_keys_path.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PRIVATE_KEY, priv_key_path.to_str().unwrap())
            .build()
            .expect("test env");

        let keys = read_gce_ssh_pubkeys(&env.context).expect("read pubkeys");
        assert!(keys.contains(&"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI test@fuchsia".to_string()));
        assert_eq!(
            read_gce_ssh_pubkey(&env.context).expect("read pubkey").as_deref(),
            Some("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI test@fuchsia")
        );
    }

    #[fuchsia::test]
    async fn test_start_tunnel_reuses_running_instance_via_gce_watcher() {
        let temp = tempfile::tempdir().expect("temp dir");
        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::GCE_INSTANCE_ROOT_DIR, temp.path().to_str().unwrap())
            .build()
            .expect("test env");

        let port_file = temp.path().join("reuse_port.txt");
        let script = format!(
            r#"import os, socket, time
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.bind(("127.0.0.1", 0))
s.listen(5)
port = s.getsockname()[1]
tmp = "{0}.tmp"
with open(tmp, "w") as f:
    f.write(str(port))
os.replace(tmp, "{0}")
while True:
    time.sleep(1)
"#,
            port_file.display()
        );

        let child = ChildGuard::new(
            Command::new("/usr/bin/python3")
                .arg("-c")
                .arg(&script)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .expect("spawn mock listener"),
        );
        let pid = child.id();

        let mut port = None;
        for _ in 0..100 {
            if let Ok(contents) = std::fs::read_to_string(&port_file) {
                if let Ok(parsed) = contents.trim().parse::<u16>() {
                    port = Some(parsed);
                    break;
                }
            }
            Timer::new(Duration::from_millis(50)).await;
        }
        let port = port.expect("mock listener should report bound port");

        let instance =
            gce_watcher::Instance::new("my-project", "us-central1-a", "running-vm").unwrap();
        let data = GceInstanceData {
            instance_name: "running-vm".to_string(),
            project: "my-project".to_string(),
            zone: "us-central1-a".to_string(),
            pid,
            ssh_port: port,
            reverse_ports: vec![8083],
            serial_number: Some("GC-REUSE123".to_string()),
            enable_nested_virtualization: None,
        };
        instance.write(&env.context, &data).expect("write instance data");

        // Starting the tunnel should detect the running healthy instance via GceWatcher and reuse
        // it immediately.
        let reused =
            GceTunnel::start_tunnel(&env.context, "my-project", "us-central1-a", "running-vm")
                .await
                .expect("reuse running tunnel");
        assert_eq!(reused, data);

        GceTunnel::stop_tunnel(&env.context, "my-project", "us-central1-a", "running-vm")
            .expect("stop tunnel");
        drop(child);
    }

    #[fuchsia::test]
    async fn test_start_tunnel_spawns_and_discovers_via_gce_watcher() {
        let temp = tempfile::tempdir().expect("temp dir");
        let log_dir = temp.path().join("logs");
        std::fs::create_dir_all(&log_dir).expect("create log dir");
        let auth_keys_path = temp.path().join("authorized_keys");
        let priv_key_path = temp.path().join("private_key");

        let mock_ssh_path = temp.path().join("mock_ssh.py");
        let script = r#"#!/usr/bin/python3
import socket
import sys
import time

port = None
args = sys.argv[1:]
for i, arg in enumerate(args):
    if arg == "-L" and i + 1 < len(args):
        port = int(args[i + 1].split(":")[0])
        break

if port is not None:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port))
    s.listen(5)
    while True:
        time.sleep(1)
"#;
        write_mock_executable(&mock_ssh_path, script);

        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::GCE_INSTANCE_ROOT_DIR, temp.path().to_str().unwrap())
            .runtime_config("log.dir", log_dir.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PUB_KEY, auth_keys_path.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PRIVATE_KEY, priv_key_path.to_str().unwrap())
            .build()
            .expect("test env");

        let config =
            GceTunnelConfig::new(&env.context, "my-project", "us-central1-a", "spawned-vm")
                .expect("tunnel config")
                .with_serial_number("GC-SPAWN123")
                .with_ssh_binary(&mock_ssh_path);

        let started = GceTunnel::start_tunnel_with_config(&env.context, config)
            .await
            .expect("start tunnel with mock ssh");

        assert_eq!(started.instance_name, "spawned-vm");
        assert_eq!(started.project, "my-project");
        assert_eq!(started.zone, "us-central1-a");
        assert_eq!(started.serial_number.as_deref(), Some("GC-SPAWN123"));
        assert!(started.is_running());

        GceTunnel::stop_tunnel(&env.context, "my-project", "us-central1-a", "spawned-vm")
            .expect("stop spawned tunnel");
    }

    #[fuchsia::test]
    async fn test_start_tunnel_retries_and_cleans_up_when_tunnel_exits_after_bind() {
        let temp = tempfile::tempdir().expect("temp dir");
        let log_dir = temp.path().join("logs");
        std::fs::create_dir_all(&log_dir).expect("create log dir");
        let auth_keys_path = temp.path().join("authorized_keys");
        let priv_key_path = temp.path().join("private_key");
        let counter_path = temp.path().join("attempt_count");

        let mock_ssh_path = temp.path().join("mock_ssh_flaky.py");
        let script = format!(
            r#"#!/usr/bin/python3
import socket
import sys
import time

counter_file = "{}"
try:
    with open(counter_file, "r") as f:
        attempt = int(f.read().strip())
except Exception:
    attempt = 0

attempt += 1
with open(counter_file, "w") as f:
    f.write(str(attempt))

port = None
args = sys.argv[1:]
for i, arg in enumerate(args):
    if arg == "-L" and i + 1 < len(args):
        port = int(args[i + 1].split(":")[0])
        break

if port is not None:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port))
    s.listen(5)
    if attempt == 1:
        # Accept the initial port_open probe connection, then immediately close and exit
        # to simulate OpenSSH binding locally and then failing remote port forwarding.
        conn, _ = s.accept()
        conn.close()
        s.close()
        sys.stderr.write("remote port forwarding failed\n")
        sys.exit(255)
    while True:
        time.sleep(1)
"#,
            counter_path.display()
        );
        write_mock_executable(&mock_ssh_path, &script);

        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::GCE_INSTANCE_ROOT_DIR, temp.path().to_str().unwrap())
            .runtime_config("log.dir", log_dir.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PUB_KEY, auth_keys_path.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PRIVATE_KEY, priv_key_path.to_str().unwrap())
            .build()
            .expect("test env");

        let config = GceTunnelConfig::new(&env.context, "my-project", "us-central1-a", "flaky-vm")
            .expect("tunnel config")
            .with_ssh_binary(&mock_ssh_path);

        let started = GceTunnel::start_tunnel_with_config(&env.context, config)
            .await
            .expect("start tunnel should succeed on retry");

        assert!(started.is_running());
        // The supervisor and the retry loop both reconnect, so only require that the failed
        // first session was followed by a successful one.
        let attempts: usize =
            std::fs::read_to_string(&counter_path).unwrap().trim().parse().unwrap();
        assert!(attempts >= 2, "expected a retry after the first session failed, got {attempts}");

        GceTunnel::stop_tunnel(&env.context, "my-project", "us-central1-a", "flaky-vm")
            .expect("stop flaky tunnel");
    }

    #[fuchsia::test]
    async fn test_start_tunnel_cleans_up_corrupt_state_file_and_leaves_no_stale_file_on_failure() {
        let temp = tempfile::tempdir().expect("temp dir");
        let log_dir = temp.path().join("logs");
        std::fs::create_dir_all(&log_dir).expect("create log dir");
        let auth_keys_path = temp.path().join("authorized_keys");
        let priv_key_path = temp.path().join("private_key");

        let mock_ssh_path = temp.path().join("mock_ssh_fail.py");
        let script = r#"#!/usr/bin/python3
import sys
sys.stderr.write("ERROR: try running gcert\n")
sys.exit(255)
"#;
        write_mock_executable(&mock_ssh_path, script);

        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::GCE_INSTANCE_ROOT_DIR, temp.path().to_str().unwrap())
            .runtime_config("log.dir", log_dir.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PUB_KEY, auth_keys_path.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PRIVATE_KEY, priv_key_path.to_str().unwrap())
            .build()
            .expect("test env");

        let instance =
            gce_watcher::Instance::new("my-project", "us-central1-a", "corrupt-fail-vm").unwrap();
        let state_path = instance.to_path(temp.path());
        std::fs::write(&state_path, b"corrupt non-json pre-existing state").unwrap();
        assert!(state_path.exists());

        let config =
            GceTunnelConfig::new(&env.context, "my-project", "us-central1-a", "corrupt-fail-vm")
                .expect("tunnel config")
                .with_ssh_binary(&mock_ssh_path);

        let res = GceTunnel::start_tunnel_with_config(&env.context, config).await;
        let err = res.expect_err("tunnel should fail").to_string();
        assert!(err.contains("gcert"), "{err}");
        assert!(!state_path.exists(), "corrupt pre-existing state file must be cleaned up");
    }

    #[fuchsia::test]
    fn test_ssh_failure_remediation() {
        assert!(ssh_failure_remediation("ERROR: try running gcert\n").unwrap().contains("gcert"),);
        assert!(
            ssh_failure_remediation(
                "You do not have access to the requested resource. Reason: [IAPAS deny]\n"
            )
            .unwrap()
            .contains("roles/iap.tunnelResourceAccessor")
        );
        assert!(
            ssh_failure_remediation("ssh: Could not resolve hostname nic0.vm.internal.gcpnode.com")
                .unwrap()
                .contains("corp-ssh-helper")
        );
        assert!(
            ssh_failure_remediation("fuchsia@host: Permission denied (publickey).")
                .unwrap()
                .contains("check-ssh-keys")
        );
        // Transient failures stay retryable.
        assert_eq!(ssh_failure_remediation("ssh: connect to host ...: Connection timed out"), None);
        assert_eq!(ssh_failure_remediation(""), None);
    }

    #[fuchsia::test]
    fn test_ssh_serial_args() {
        let args = ssh_serial_args(
            "my-proj",
            "us-central1-a",
            "my-vm",
            1,
            std::path::Path::new("/tmp/id_ed25519"),
        );
        assert_eq!(
            args,
            vec![
                "-T",
                "-p",
                "9600",
                "-i",
                "/tmp/id_ed25519",
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
                "-o",
                "ConnectTimeout=5",
                "-o",
                "LogLevel=ERROR",
                "my-proj.us-central1-a.my-vm.fuchsia.port=1@us-central1-ssh-serialport.googleapis.com",
            ]
        );
    }

    #[fuchsia::test]
    async fn test_stream_ssh_serial_with_binary() {
        let temp = tempfile::tempdir().expect("temp dir");
        let auth_keys_path = temp.path().join("authorized_keys");
        let priv_key_path = temp.path().join("private_key");

        let mock_ssh_path = temp.path().join("mock_ssh_serial.py");
        let script = r#"#!/usr/bin/python3
import sys
import time

sys.stdout.write("[00000.000] Welcome to Zircon!\n")
sys.stdout.flush()
time.sleep(60)
"#;
        write_mock_executable(&mock_ssh_path, script);

        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::SSH_PUB_KEY, auth_keys_path.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PRIVATE_KEY, priv_key_path.to_str().unwrap())
            .build()
            .expect("test env");

        let mut buf = Vec::new();
        GceTunnel::stream_ssh_serial_with_binary(
            &env.context,
            "my-proj",
            "us-central1-a",
            "my-vm",
            1,
            false,
            &mock_ssh_path,
            &mut buf,
        )
        .await
        .expect("stream ssh serial should succeed");

        assert_eq!(String::from_utf8(buf).unwrap(), "[00000.000] Welcome to Zircon!\n");
    }

    #[fuchsia::test]
    fn test_ssh_tunnel_mode_parsing_and_config() {
        assert_eq!(SshTunnelMode::parse("").unwrap(), SshTunnelMode::Direct);
        assert_eq!(SshTunnelMode::parse("direct").unwrap(), SshTunnelMode::Direct);
        assert_eq!(SshTunnelMode::parse("IAP").unwrap(), SshTunnelMode::Iap);
        assert!(matches!(
            SshTunnelMode::parse("bogus").unwrap_err(),
            GceError::InvalidConfig { key: GCE_SSH_TUNNEL_MODE_KEY, .. }
        ));

        let default_env = ffx_config::test_init().expect("default env");
        let default_cfg =
            GceTunnelConfig::new(&default_env.context, "my-proj", "us-central1-a", "my-vm")
                .unwrap();
        assert_eq!(default_cfg.tunnel_mode, SshTunnelMode::Direct);
        assert_eq!(default_cfg.iap_gcloud_binary, PathBuf::from("gcloud"));

        let iap_env = ffx_config::test_env()
            .user_config(GCE_SSH_TUNNEL_MODE_KEY, "iap")
            .user_config(GCE_IAP_GCLOUD_BINARY_KEY, "/opt/google-cloud-sdk/bin/gcloud")
            .build()
            .expect("iap env");
        let iap_cfg =
            GceTunnelConfig::new(&iap_env.context, "my-proj", "us-central1-a", "my-vm").unwrap();
        assert_eq!(iap_cfg.tunnel_mode, SshTunnelMode::Iap);
        assert_eq!(iap_cfg.iap_gcloud_binary, PathBuf::from("/opt/google-cloud-sdk/bin/gcloud"));
    }

    #[fuchsia::test]
    fn test_build_ssh_args_direct_and_iap() {
        let env = ffx_config::test_init().expect("test env");
        let instance =
            gce_watcher::Instance::new("my-proj", "us-central1-a", "my-vm").expect("instance");
        let key = std::path::Path::new("/tmp/id_ed25519");

        let direct_cfg = GceTunnelConfig::new(&env.context, "my-proj", "us-central1-a", "my-vm")
            .unwrap()
            .with_reverse_ports(vec![8083]);
        let direct_args = build_ssh_args(&direct_cfg, &instance, 22222, key);
        assert!(direct_args.contains(&"22222:localhost:22".to_string()));
        assert!(direct_args.contains(&"8083:localhost:8083".to_string()));
        assert!(direct_args.contains(&"ControlMaster=no".to_string()));
        assert!(direct_args.contains(&"ControlPath=none".to_string()));
        assert!(direct_args.contains(&"ConnectTimeout=5".to_string()));
        assert!(!direct_args.iter().any(|a| a.starts_with("ProxyCommand=")));
        assert_eq!(
            direct_args.last().map(String::as_str),
            Some("nic0.my-vm.us-central1-a.c.my-proj.internal.gcpnode.com")
        );

        let iap_cfg = direct_cfg
            .clone()
            .with_tunnel_mode(SshTunnelMode::Iap)
            .with_iap_gcloud_binary("/opt/google-cloud-sdk/bin/gcloud");
        let iap_args = build_ssh_args(&iap_cfg, &instance, 22223, key);
        assert!(iap_args.contains(&"22223:localhost:22".to_string()));
        assert!(iap_args.contains(&"ConnectTimeout=20".to_string()));
        assert!(
            iap_args.contains(
                &"ProxyCommand=/opt/google-cloud-sdk/bin/gcloud compute start-iap-tunnel my-vm %p \
              --project=my-proj --zone=us-central1-a --listen-on-stdin --quiet"
                    .to_string()
            )
        );
        assert_eq!(iap_args.last().map(String::as_str), Some("fuchsia@my-vm"));

        // Paths containing spaces are shell-quoted in ProxyCommand.
        let spaced_cfg = direct_cfg
            .with_tunnel_mode(SshTunnelMode::Iap)
            .with_iap_gcloud_binary("/opt/my cloud sdk/bin/gcloud");
        let spaced_args = build_ssh_args(&spaced_cfg, &instance, 22224, key);
        assert!(
            spaced_args.contains(
                &"ProxyCommand='/opt/my cloud sdk/bin/gcloud' compute start-iap-tunnel my-vm %p \
              --project=my-proj --zone=us-central1-a --listen-on-stdin --quiet"
                    .to_string()
            )
        );
    }

    #[fuchsia::test]
    async fn test_start_tunnel_spawns_iap_mode_and_discovers_via_gce_watcher() {
        let temp = tempfile::tempdir().expect("temp dir");
        let log_dir = temp.path().join("logs");
        std::fs::create_dir_all(&log_dir).expect("create log dir");
        let auth_keys_path = temp.path().join("authorized_keys");
        let priv_key_path = temp.path().join("private_key");
        let args_record_path = temp.path().join("recorded_ssh_args.txt");

        let mock_ssh_path = temp.path().join("mock_ssh_iap.py");
        let script = format!(
            r#"#!/usr/bin/python3
import socket
import sys
import time

args = sys.argv[1:]
with open("{}", "w") as f:
    f.write("\n".join(args))

port = None
for i, arg in enumerate(args):
    if arg == "-L" and i + 1 < len(args):
        port = int(args[i + 1].split(":")[0])
        break

if port is not None:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port))
    s.listen(5)
    while True:
        time.sleep(1)
"#,
            args_record_path.display()
        );
        write_mock_executable(&mock_ssh_path, &script);

        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::GCE_INSTANCE_ROOT_DIR, temp.path().to_str().unwrap())
            .runtime_config("log.dir", log_dir.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PUB_KEY, auth_keys_path.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PRIVATE_KEY, priv_key_path.to_str().unwrap())
            .user_config(GCE_SSH_TUNNEL_MODE_KEY, "iap")
            .user_config(GCE_IAP_GCLOUD_BINARY_KEY, "/opt/google-cloud-sdk/bin/gcloud")
            .build()
            .expect("test env");

        let config = GceTunnelConfig::new(&env.context, "my-project", "us-central1-a", "iap-vm")
            .expect("tunnel config")
            .with_ssh_binary(&mock_ssh_path);

        let started = GceTunnel::start_tunnel_with_config(&env.context, config)
            .await
            .expect("start IAP tunnel");
        assert_eq!(started.instance_name, "iap-vm");
        assert!(started.is_running());

        let recorded = std::fs::read_to_string(&args_record_path).expect("read recorded args");
        assert!(
            recorded.contains(
                "ProxyCommand=/opt/google-cloud-sdk/bin/gcloud compute start-iap-tunnel iap-vm %p \
                 --project=my-project --zone=us-central1-a --listen-on-stdin --quiet"
            ),
            "recorded ssh args:\n{recorded}"
        );
        assert!(recorded.lines().last() == Some("fuchsia@iap-vm"), "recorded:\n{recorded}");

        GceTunnel::stop_tunnel(&env.context, "my-project", "us-central1-a", "iap-vm")
            .expect("stop IAP tunnel");
    }

    #[fuchsia::test]
    fn test_ssh_failure_remediation_iap() {
        assert!(
            ssh_failure_remediation("/bin/sh: 1: gcloud: not found\n")
                .unwrap()
                .contains("gce.iap_gcloud_binary")
        );
        assert!(
            ssh_failure_remediation(
                "ERROR: (gcloud.compute.start-iap-tunnel) Error while connecting [4033: 'not authorized'].\n"
            )
            .unwrap()
            .contains("roles/iap.tunnelResourceAccessor")
        );
        // Transient IAP boot failures (e.g., port 22 not listening yet) remain retryable.
        assert_eq!(
            ssh_failure_remediation(
                "ERROR: (gcloud.compute.start-iap-tunnel) While checking if a connection can be made: Error while connecting [4003: 'failed to connect to backend'].\n"
            ),
            None
        );
    }

    #[fuchsia::test]
    fn test_port_check_poll_budget_scales_with_tunnel_mode() {
        // Direct mode preserves the original 30s (300 polls at 100ms) budget.
        assert_eq!(SshTunnelMode::Direct.connect_timeout_secs(), 5);
        assert_eq!(SshTunnelMode::Direct.supervisor_retry_cycle_secs(), 19);
        assert_eq!(SshTunnelMode::Direct.max_port_check_polls(), 300);

        // IAP mode scales above its 64s (3 * 20s + 2 * 2s) retry cycle so a slow IAP handshake
        // is not killed mid-retry.
        assert_eq!(SshTunnelMode::Iap.connect_timeout_secs(), 20);
        assert_eq!(SshTunnelMode::Iap.supervisor_retry_cycle_secs(), 64);
        assert_eq!(SshTunnelMode::Iap.max_port_check_polls(), 750);

        for mode in [SshTunnelMode::Direct, SshTunnelMode::Iap] {
            let poll_budget = PORT_CHECK_INTERVAL * mode.max_port_check_polls() as u32;
            let retry_cycle = Duration::from_secs(u64::from(mode.supervisor_retry_cycle_secs()));
            assert!(
                poll_budget > retry_cycle,
                "mode {mode:?}: poll budget {poll_budget:?} must exceed retry cycle {retry_cycle:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[fuchsia::test]
    fn test_is_tunnel_port_ready_checks_process_group_ownership() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind listener");
        let port = listener.local_addr().expect("local addr").port();

        // Spawn a separate process group that does NOT own `listener`.
        let child = Command::new("/bin/sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn dummy process group");
        let other_pgid = child.id();
        let _guard = ChildGuard::new(child);

        assert!(
            !is_tunnel_port_ready(other_pgid, port),
            "port bound by another process group must not be reported ready"
        );

        let self_pgid = nix::unistd::getpgrp().as_raw() as u32;
        assert!(
            is_tunnel_port_ready(self_pgid, port),
            "port bound by the target process group must be reported ready"
        );
    }

    #[cfg(target_os = "linux")]
    #[fuchsia::test]
    fn test_parse_listening_socket_inodes_filters_ipv4_loopback_addrs() {
        let ipv4_hex = |ip: std::net::Ipv4Addr| format!("{:08X}", u32::from_ne_bytes(ip.octets()));
        let ipv6_hex = |ip: std::net::Ipv6Addr| {
            ip.octets()
                .chunks_exact(4)
                .map(|c| format!("{:08X}", u32::from_ne_bytes([c[0], c[1], c[2], c[3]])))
                .collect::<String>()
        };
        let port_hex = "1F90"; // 8080
        let sample = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
             0: {lo4}:{port_hex} 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 111\n\
             1: {any4}:{port_hex} 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 222\n\
             2: {other4}:{port_hex} 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 333\n\
             3: {any6}:{port_hex} 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 444\n\
             4: {v4mapped}:{port_hex} 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 555\n\
             5: {lo6}:{port_hex} 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 666\n",
            lo4 = ipv4_hex(std::net::Ipv4Addr::LOCALHOST),
            any4 = ipv4_hex(std::net::Ipv4Addr::UNSPECIFIED),
            other4 = ipv4_hex(std::net::Ipv4Addr::new(10, 0, 0, 1)),
            any6 = ipv6_hex(std::net::Ipv6Addr::UNSPECIFIED),
            v4mapped = ipv6_hex(std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
            lo6 = ipv6_hex(std::net::Ipv6Addr::LOCALHOST),
        );
        let inodes = parse_listening_socket_inodes(&sample, 8080);
        assert_eq!(inodes, vec!["socket:[111]", "socket:[222]", "socket:[444]", "socket:[555]"]);
    }

    #[fuchsia::test]
    async fn test_start_tunnel_truncates_stale_log_before_first_attempt() {
        let temp = tempfile::tempdir().expect("temp dir");
        let log_dir = temp.path().join("logs");
        std::fs::create_dir_all(&log_dir).expect("create log dir");
        let auth_keys_path = temp.path().join("authorized_keys");
        let priv_key_path = temp.path().join("private_key");

        let instance =
            gce_watcher::Instance::new("my-project", "us-central1-a", "stale-log-vm").unwrap();
        let stale_log = log_dir.join(format!("gce_{}.log", instance.to_file_stem()));
        std::fs::write(&stale_log, "ERROR: try running gcert\n").expect("write stale error log");

        let mock_ssh_path = temp.path().join("mock_ssh_slow_ok.py");
        let script = r#"#!/usr/bin/python3
import socket
import sys
import time

time.sleep(0.25)
port = None
args = sys.argv[1:]
for i, arg in enumerate(args):
    if arg == "-L" and i + 1 < len(args):
        port = int(args[i + 1].split(":")[0])
        break

if port is not None:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port))
    s.listen(5)
    while True:
        time.sleep(1)
"#;
        write_mock_executable(&mock_ssh_path, script);

        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::GCE_INSTANCE_ROOT_DIR, temp.path().to_str().unwrap())
            .runtime_config("log.dir", log_dir.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PUB_KEY, auth_keys_path.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PRIVATE_KEY, priv_key_path.to_str().unwrap())
            .build()
            .expect("test env");

        let config =
            GceTunnelConfig::new(&env.context, "my-project", "us-central1-a", "stale-log-vm")
                .expect("tunnel config")
                .with_ssh_binary(&mock_ssh_path);

        let started = GceTunnel::start_tunnel_with_config(&env.context, config)
            .await
            .expect("stale error in prior log must not fail new tunnel attempt");
        assert!(started.is_running());

        GceTunnel::stop_tunnel(&env.context, "my-project", "us-central1-a", "stale-log-vm")
            .expect("stop tunnel");
    }

    struct StopTunnelGuard<'a> {
        ctx: &'a EnvironmentContext,
        project: &'a str,
        zone: &'a str,
        instance_name: &'a str,
    }

    impl Drop for StopTunnelGuard<'_> {
        fn drop(&mut self) {
            let _ = GceTunnel::stop_tunnel(self.ctx, self.project, self.zone, self.instance_name);
        }
    }

    #[fuchsia::test]
    async fn test_start_tunnel_records_nested_virtualization_metadata() {
        let temp = tempfile::tempdir().expect("temp dir");
        let log_dir = temp.path().join("logs");
        std::fs::create_dir_all(&log_dir).expect("create log dir");
        let auth_keys_path = temp.path().join("authorized_keys");
        let priv_key_path = temp.path().join("private_key");

        let mock_ssh_path = temp.path().join("mock_ssh_nested.py");
        let script = r#"#!/usr/bin/python3
import socket
import sys
import time

port = None
args = sys.argv[1:]
for i, arg in enumerate(args):
    if arg == "-L" and i + 1 < len(args):
        port = int(args[i + 1].split(":")[0])
        break

if port is not None:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port))
    s.listen(5)
    while True:
        time.sleep(1)
"#;
        write_mock_executable(&mock_ssh_path, script);

        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::GCE_INSTANCE_ROOT_DIR, temp.path().to_str().unwrap())
            .runtime_config("log.dir", log_dir.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PUB_KEY, auth_keys_path.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PRIVATE_KEY, priv_key_path.to_str().unwrap())
            .build()
            .expect("test env");

        let _stop_guard = StopTunnelGuard {
            ctx: &env.context,
            project: "my-project",
            zone: "us-central1-a",
            instance_name: "nested-vm",
        };

        let default_cfg =
            GceTunnelConfig::new(&env.context, "my-project", "us-central1-a", "nested-vm")
                .expect("default tunnel config");
        assert_eq!(default_cfg.enable_nested_virtualization, None);

        let nested_cfg = default_cfg
            .clone()
            .with_serial_number("GC-NESTED")
            .with_enable_nested_virtualization(true)
            .with_ssh_binary(&mock_ssh_path);
        assert_eq!(nested_cfg.enable_nested_virtualization, Some(true));

        let started = GceTunnel::start_tunnel_with_config(&env.context, nested_cfg.clone())
            .await
            .expect("start nested tunnel");
        assert_eq!(started.enable_nested_virtualization, Some(true));

        let inst = gce_watcher::Instance::new("my-project", "us-central1-a", "nested-vm").unwrap();
        let on_disk = inst.read(&env.context).unwrap().expect("state file on disk");
        assert_eq!(on_disk.enable_nested_virtualization, Some(true));

        // Matching config and unspecified config both reuse the running tunnel.
        let reused_matching = GceTunnel::start_tunnel_with_config(&env.context, nested_cfg)
            .await
            .expect("reuse matching nested tunnel");
        assert_eq!(reused_matching.pid, started.pid);
        assert_eq!(reused_matching.ssh_port, started.ssh_port);

        let reused_unspecified =
            GceTunnel::start_tunnel(&env.context, "my-project", "us-central1-a", "nested-vm")
                .await
                .expect("reuse tunnel when nested virt is unspecified");
        assert_eq!(reused_unspecified.pid, started.pid);
        assert_eq!(reused_unspecified.enable_nested_virtualization, Some(true));

        // Updating nested virt metadata updates the state file in place without tearing down the
        // healthy tunnel or rotating its port.
        let non_nested_cfg = default_cfg
            .with_serial_number("GC-NESTED")
            .with_enable_nested_virtualization(false)
            .with_ssh_binary(&mock_ssh_path);
        let updated = GceTunnel::start_tunnel_with_config(&env.context, non_nested_cfg)
            .await
            .expect("reuse tunnel and update metadata in place");
        assert_eq!(updated.pid, started.pid);
        assert_eq!(updated.ssh_port, started.ssh_port);
        assert_eq!(updated.enable_nested_virtualization, Some(false));

        let updated_on_disk = inst.read(&env.context).unwrap().expect("updated state file");
        assert_eq!(updated_on_disk.enable_nested_virtualization, Some(false));

        GceTunnel::stop_tunnel(&env.context, "my-project", "us-central1-a", "nested-vm")
            .expect("stop tunnel");
    }

    #[fuchsia::test]
    async fn test_start_tunnel_reuses_legacy_none_as_disabled() {
        let temp = tempfile::tempdir().expect("temp dir");
        let log_dir = temp.path().join("logs");
        std::fs::create_dir_all(&log_dir).expect("create log dir");
        let auth_keys_path = temp.path().join("authorized_keys");
        let priv_key_path = temp.path().join("private_key");

        let mock_ssh_path = temp.path().join("mock_ssh_legacy_none.py");
        let script = r#"#!/usr/bin/python3
import socket
import sys
import time

port = None
args = sys.argv[1:]
for i, arg in enumerate(args):
    if arg == "-L" and i + 1 < len(args):
        port = int(args[i + 1].split(":")[0])
        break

if port is not None:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port))
    s.listen(5)
    while True:
        time.sleep(1)
"#;
        write_mock_executable(&mock_ssh_path, script);

        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::GCE_INSTANCE_ROOT_DIR, temp.path().to_str().unwrap())
            .runtime_config("log.dir", log_dir.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PUB_KEY, auth_keys_path.to_str().unwrap())
            .runtime_config(ffx_config::keys::SSH_PRIVATE_KEY, priv_key_path.to_str().unwrap())
            .build()
            .expect("test env");

        let _stop_guard = StopTunnelGuard {
            ctx: &env.context,
            project: "my-project",
            zone: "us-central1-a",
            instance_name: "legacy-vm",
        };

        // Legacy tunnel state with `enable_nested_virtualization: None`.
        let legacy_cfg =
            GceTunnelConfig::new(&env.context, "my-project", "us-central1-a", "legacy-vm")
                .expect("legacy tunnel config")
                .with_ssh_binary(&mock_ssh_path);
        assert_eq!(legacy_cfg.enable_nested_virtualization, None);
        let started = GceTunnel::start_tunnel_with_config(&env.context, legacy_cfg.clone())
            .await
            .expect("start legacy tunnel");
        assert_eq!(started.enable_nested_virtualization, None);

        let inst = gce_watcher::Instance::new("my-project", "us-central1-a", "legacy-vm").unwrap();

        // Requesting `Some(false)` reuses the live tunnel and records `Some(false)` in place.
        let disabled_cfg = legacy_cfg.clone().with_enable_nested_virtualization(false);
        let reused_disabled = GceTunnel::start_tunnel_with_config(&env.context, disabled_cfg)
            .await
            .expect("reuse legacy tunnel when nested virt is disabled");
        assert_eq!(reused_disabled.pid, started.pid);
        assert_eq!(reused_disabled.ssh_port, started.ssh_port);
        assert_eq!(reused_disabled.enable_nested_virtualization, Some(false));
        assert_eq!(
            inst.read(&env.context).unwrap().expect("state file").enable_nested_virtualization,
            Some(false)
        );

        // Requesting `Some(true)` preserves the live tunnel and updates metadata in place.
        let enabled_cfg = legacy_cfg.clone().with_enable_nested_virtualization(true);
        let reused_enabled = GceTunnel::start_tunnel_with_config(&env.context, enabled_cfg)
            .await
            .expect("reuse legacy tunnel and update nested virt metadata in place");
        assert_eq!(reused_enabled.pid, started.pid);
        assert_eq!(reused_enabled.ssh_port, started.ssh_port);
        assert_eq!(reused_enabled.enable_nested_virtualization, Some(true));
        assert_eq!(
            inst.read(&env.context).unwrap().expect("state file").enable_nested_virtualization,
            Some(true)
        );

        // Reusing with `None` keeps existing `Some(true)` metadata intact.
        let reused_unspecified = GceTunnel::start_tunnel_with_config(&env.context, legacy_cfg)
            .await
            .expect("reuse tunnel when nested virt is unspecified");
        assert_eq!(reused_unspecified.pid, started.pid);
        assert_eq!(reused_unspecified.ssh_port, started.ssh_port);
        assert_eq!(reused_unspecified.enable_nested_virtualization, Some(true));
        assert_eq!(
            inst.read(&env.context).unwrap().expect("state file").enable_nested_virtualization,
            Some(true)
        );

        GceTunnel::stop_tunnel(&env.context, "my-project", "us-central1-a", "legacy-vm")
            .expect("stop tunnel");
    }
}
