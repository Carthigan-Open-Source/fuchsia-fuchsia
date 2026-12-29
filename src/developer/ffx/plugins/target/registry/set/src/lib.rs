// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use ffx_config::EnvironmentContext;
use ffx_target::info::RemoteControlState;
use ffx_target::{RegisteredTarget, TargetInfo, TargetInfoQuery, TransportConfig};
use ffx_target_registry_common::{RegistryEntry, RegistryError, parse_query};
use ffx_target_registry_set_args::SetCommand;
use ffx_writer::VerifiedMachineWriter;
use fho::{FfxMain, FfxTool};
use fuchsia_async::TimeoutExt as _;
use schemars::JsonSchema;
use serde::Serialize;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

// How long to wait for a target given by address to identify itself. These match
// what `ffx target list` uses to probe a target.
const IDENTIFY_TIMEOUT_CONFIG: &str = "target.host_pipe_ssh_timeout";
const DEFAULT_IDENTIFY_TIMEOUT_MS: u64 = 10000;

/// The result of `ffx target registry set`.
#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub struct SetOutput {
    /// The registry file that was written.
    pub path: PathBuf,
    /// Every entry now in the registry.
    pub targets: Vec<RegistryEntry>,
}

impl fmt::Display for SetOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Registered {} target(s) in {}", self.targets.len(), self.path.display())?;
        for target in &self.targets {
            write!(f, "\n  {target}")?;
        }
        Ok(())
    }
}

#[derive(FfxTool)]
#[target(None)]
#[main_error(RegistryError)]
pub struct SetTool {
    #[command]
    cmd: SetCommand,
    context: EnvironmentContext,
}

fho::embedded_plugin!(SetTool, RegistryError);

impl FfxMain for SetTool {
    type Error = RegistryError;

    type Writer = VerifiedMachineWriter<SetOutput>;

    async fn main(self, mut writer: Self::Writer) -> Result<(), RegistryError> {
        let output = self.set(&self.cmd).await?;
        writer.machine_or(&output, &output)?;
        Ok(())
    }
}

impl SetTool {
    // Replaces the registry with one entry for each of the command's queries
    // (or all currently reachable targets when `--all` is set).
    async fn set(&self, cmd: &SetCommand) -> Result<SetOutput, RegistryError> {
        if cmd.all && !cmd.queries.is_empty() {
            return Err(RegistryError::AllWithQueries);
        }
        if !cmd.all && cmd.queries.is_empty() {
            return Err(RegistryError::NoQueries(
                "Pass `--all` or a serial number (`id:<serial>`), nodename, or address for each target to register.",
            ));
        }
        // Fail on configuration problems before spending time on discovery.
        ffx_target::targets_file_path(&self.context).map_err(|e| RegistryError::Write(e.into()))?;
        let infos = if cmd.all {
            if TransportConfig::from_context(&self.context).network
                && !ffx_target::has_ssh_priv_key(&self.context)
            {
                return Err(RegistryError::MissingSshPrivKey);
            }
            let discovered =
                ffx_target::list_targets(&self.context, TargetInfoQuery::First, true, true, true)
                    .await
                    .map_err(RegistryError::Discovery)?;
            select_all_targets(discovered)?
        } else {
            let queries = cmd
                .queries
                .iter()
                .map(|query| Ok((query.clone(), parse_query(query)?)))
                .collect::<Result<Vec<_>, RegistryError>>()?;
            if queries.iter().any(|(_, parsed)| needs_ssh_key(parsed))
                && !ffx_target::has_ssh_priv_key(&self.context)
            {
                return Err(RegistryError::MissingSshPrivKey);
            }
            let mut found = Vec::with_capacity(queries.len());
            for (query, parsed) in queries {
                let infos = self.find_targets(&query, parsed).await?;
                found.push((query, infos));
            }
            select_targets(found)?
        };
        let path =
            ffx_target::register_targets(&self.context, &infos).map_err(RegistryError::Write)?;
        let targets = infos
            .iter()
            .filter_map(RegisteredTarget::from_target_info)
            .map(|target| RegistryEntry::from(&target))
            .collect();
        Ok(SetOutput { path, targets })
    }

    // Returns the targets that match `query`. A symbolic query (a serial number
    // or nodename) is looked up by discovery. An address is connected to
    // directly, since the target may not be discoverable.
    async fn find_targets(
        &self,
        query: &str,
        parsed: TargetInfoQuery,
    ) -> Result<Vec<TargetInfo>, RegistryError> {
        let Some(addr) = parsed.get_target_addr() else {
            return ffx_target::list_targets(&self.context, parsed, true, true, true)
                .await
                .map_err(RegistryError::Discovery);
        };

        let unidentified =
            |reason: String| RegistryError::Unidentified { query: query.to_string(), reason };
        let timeout = Duration::from_millis(
            self.context.get(IDENTIFY_TIMEOUT_CONFIG).unwrap_or(DEFAULT_IDENTIFY_TIMEOUT_MS),
        );
        let identify = async {
            let resolution = ffx_target::resolve_target_address(&parsed, false, &self.context)
                .await
                .map_err(|e| unidentified(e.to_string()))?;
            resolution
                .get_target_info(addr, &self.context)
                .await
                .map_err(|e| unidentified(format!("{e:#}")))
        };
        let info = identify
            .on_timeout(timeout, || {
                Err(unidentified(format!("no response within {} ms", timeout.as_millis())))
            })
            .await?;
        Ok(vec![info])
    }
}

// Checks that each query found exactly one target that can be registered, and
// that no two queries found the same target. Returns the targets in query order.
fn select_targets(found: Vec<(String, Vec<TargetInfo>)>) -> Result<Vec<TargetInfo>, RegistryError> {
    let mut selected: Vec<(String, RegisteredTarget, TargetInfo)> = Vec::new();
    for (query, mut infos) in found {
        let info = match infos.len() {
            0 => return Err(RegistryError::NotFound(query)),
            1 => infos.remove(0),
            count => return Err(RegistryError::Ambiguous { query, count }),
        };
        let Some(target) = RegisteredTarget::from_target_info(&info) else {
            return Err(RegistryError::NotRegistrable(query));
        };
        if let Some((first, _, _)) =
            selected.iter().find(|(_, other, _)| same_target(other, &target))
        {
            return Err(RegistryError::Duplicate { first: first.clone(), second: query });
        }
        selected.push((query, target, info));
    }
    Ok(selected.into_iter().map(|(_, _, info)| info).collect())
}

// Filters discovered targets to reachable, registrable ones and deduplicates entries
// that refer to the same target (by address or serial number), preferring discovered
// targets over manual ones.
fn select_all_targets(mut infos: Vec<TargetInfo>) -> Result<Vec<TargetInfo>, RegistryError> {
    infos.sort_by_key(|info| info.is_manual);
    let mut selected: Vec<(RegisteredTarget, TargetInfo)> = Vec::new();
    for info in infos {
        if info.rcs_state != RemoteControlState::Up {
            continue;
        }
        let Some(target) = RegisteredTarget::from_target_info(&info) else {
            continue;
        };
        if selected.iter().any(|(existing, _)| same_all_target(existing, &target)) {
            continue;
        }
        selected.push((target, info));
    }
    if selected.is_empty() {
        return Err(RegistryError::NoTargetsFound);
    }
    Ok(selected.into_iter().map(|(_, info)| info).collect())
}

// Whether two registry entries discovered by `--all` describe the same target: the same
// address or the same non-default serial number. Unlike `same_target` for explicit queries,
// this does not collapse distinct addresses that merely share a nodename without serials.
fn same_all_target(a: &RegisteredTarget, b: &RegisteredTarget) -> bool {
    a.address.optional_port_str() == b.address.optional_port_str()
        || matches!((&a.id, &b.id), (Some(a_id), Some(b_id)) if a_id == b_id)
}

// Returns whether identifying the target of `query` may connect over SSH: a network
// address does, and a target found by discovery may be reachable only over the network.
// USB, VSOCK, and UART addresses never use SSH.
fn needs_ssh_key(query: &TargetInfoQuery) -> bool {
    !matches!(query, TargetInfoQuery::Usb(_) | TargetInfoQuery::VSock(_) | TargetInfoQuery::Uart(_))
}

// Whether two registry entries describe one target: the same address, the same
// serial number, or, when either has no serial number, the same nodename. Addresses
// are compared as written to the registry, where an SSH address's port 22 and an
// unspecified port are the same.
fn same_target(a: &RegisteredTarget, b: &RegisteredTarget) -> bool {
    if a.address.optional_port_str() == b.address.optional_port_str() {
        return true;
    }
    match (&a.id, &b.id) {
        (Some(a_id), Some(b_id)) => a_id == b_id,
        _ => a.nodename.is_some() && a.nodename == b.nodename,
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use assert_matches::assert_matches;
    use ffx_config::environment::ExecutableKind;
    use ffx_target::info::TargetState;
    use ffx_writer::{Format, TestBuffers};

    fn product(nodename: &str, serial: Option<&str>, addr: &str) -> TargetInfo {
        TargetInfo {
            nodename: Some(nodename.to_string()),
            serial_number: serial.map(str::to_string),
            addresses: vec![addr.parse().unwrap()],
            rcs_state: RemoteControlState::Up,
            target_state: TargetState::Product,
            ..Default::default()
        }
    }

    fn found(query: &str, infos: Vec<TargetInfo>) -> (String, Vec<TargetInfo>) {
        (query.to_string(), infos)
    }

    // Returns a strict-mode tool that runs `registry set` with `queries`,
    // configured with `shared_data` and the extra `key=value` settings.
    fn strict_tool(shared_data: &std::path::Path, config: &[&str], queries: &[&str]) -> SetTool {
        let mut settings = vec![format!("shared_data={}", shared_data.display())];
        settings.extend(config.iter().map(|c| c.to_string()));
        let runtime_args = ffx_config::runtime::populate_runtime(&settings, None).unwrap();
        let context = EnvironmentContext::strict(ExecutableKind::Test, runtime_args).unwrap();
        let cmd =
            SetCommand { all: false, queries: queries.iter().map(|q| q.to_string()).collect() };
        SetTool { cmd, context }
    }

    #[fuchsia::test]
    fn test_select_targets_keeps_query_order() {
        let a = product("a", Some("SERIAL-A"), "127.0.0.1:8022");
        let b = product("b", Some("SERIAL-B"), "127.0.0.1:8023");

        let selected = select_targets(vec![
            found("id:SERIAL-B", vec![b.clone()]),
            found("127.0.0.1:8022", vec![a.clone()]),
        ])
        .unwrap();

        assert_eq!(selected, vec![b, a]);
    }

    #[fuchsia::test]
    fn test_select_targets_rejects_query_with_no_match() {
        let a = product("a", Some("SERIAL-A"), "127.0.0.1:8022");

        let err =
            select_targets(vec![found("a", vec![a]), found("id:MISSING", vec![])]).unwrap_err();

        assert_matches!(err, RegistryError::NotFound(q) if q == "id:MISSING");
    }

    #[fuchsia::test]
    fn test_select_targets_rejects_ambiguous_query() {
        // Emulators can share a nodename, so a nodename query may match several.
        let a = product("fuchsia-emulator", Some("EM-1"), "127.0.0.1:8022");
        let b = product("fuchsia-emulator", Some("EM-2"), "127.0.0.1:8023");

        let err = select_targets(vec![found("fuchsia-emulator", vec![a, b])]).unwrap_err();

        assert_matches!(
            err,
            RegistryError::Ambiguous { query, count: 2 } if query == "fuchsia-emulator"
        );
    }

    #[fuchsia::test]
    fn test_select_targets_rejects_target_without_product_address() {
        let fastboot = TargetInfo {
            target_state: TargetState::Fastboot,
            ..product("a", Some("SERIAL-A"), "127.0.0.1:8022")
        };
        let no_address = TargetInfo { addresses: vec![], ..product("b", None, "127.0.0.1:8023") };

        for (query, info) in [("id:SERIAL-A", fastboot), ("b", no_address)] {
            let err = select_targets(vec![found(query, vec![info])]).unwrap_err();
            assert_matches!(err, RegistryError::NotRegistrable(q) if q == query);
        }
    }

    #[fuchsia::test]
    fn test_select_targets_rejects_two_queries_for_one_target() {
        let by_serial = product("a", Some("SERIAL-A"), "127.0.0.1:8022");
        // The same device seen over a second transport.
        let same_serial = product("a", Some("SERIAL-A"), "usb:cid:3");
        // No serial number, so only the nodename can tell it apart.
        let same_name = product("a", None, "127.0.0.1:9000");
        let same_address = product("other", Some("SERIAL-X"), "127.0.0.1:8022");
        let by_address = product("b", Some("SERIAL-B"), "192.168.1.50");
        // Port 22 is the SSH port an address without a port connects to.
        let same_address_with_port = product("other", Some("SERIAL-Y"), "192.168.1.50:22");

        for (first, second) in [
            (&by_serial, same_serial),
            (&by_serial, same_name),
            (&by_serial, same_address),
            (&by_address, same_address_with_port),
        ] {
            let err = select_targets(vec![
                found("first", vec![first.clone()]),
                found("second", vec![second]),
            ])
            .unwrap_err();
            assert_matches!(
                err,
                RegistryError::Duplicate { first, second } if first == "first" && second == "second"
            );
        }
    }

    #[fuchsia::test]
    fn test_select_targets_accepts_shared_nodename_with_distinct_serials() {
        let a = product("fuchsia-emulator", Some("EM-1"), "127.0.0.1:8022");
        let b = product("fuchsia-emulator", Some("EM-2"), "127.0.0.1:8023");

        let selected =
            select_targets(vec![found("id:EM-1", vec![a]), found("id:EM-2", vec![b])]).unwrap();

        assert_eq!(selected.len(), 2);
    }

    #[fuchsia::test]
    async fn test_set_allows_non_strict() {
        let env = ffx_config::test_init().unwrap();
        let cmd = SetCommand { all: false, queries: vec!["".to_string()] };
        let tool = SetTool { cmd, context: env.context.clone() };
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::new_test(None, &buffers);

        let err = tool.main(writer).await.unwrap_err();

        assert_matches!(err, RegistryError::InvalidQuery { query, .. } if query.is_empty());
    }

    #[fuchsia::test]
    async fn test_set_all_with_queries_fails() {
        let dir = tempfile::tempdir().unwrap();
        let mut tool = strict_tool(dir.path(), &[], &["id:SERIAL-A"]);
        tool.cmd.all = true;
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::new_test(None, &buffers);

        let err = tool.main(writer).await.unwrap_err();

        assert_matches!(err, RegistryError::AllWithQueries);
    }

    #[fuchsia::test]
    fn test_select_all_targets_filters_and_deduplicates() {
        let mut manual_dup_ip = product("dut", None, "192.168.1.10");
        manual_dup_ip.is_manual = true;
        let discovered_dup_ip = product("dut", Some("SER-10"), "192.168.1.10:22");

        let mut manual_dup_serial = product("dut-s", Some("SER-S"), "10.0.0.1:22");
        manual_dup_serial.is_manual = true;
        let discovered_dup_serial = product("dut-s", Some("SER-S"), "usb:cid:3");

        let same_name_other_serial = product("dut", Some("SER-20"), "192.168.1.20:22");
        let same_name_no_serial = product("dut", None, "192.168.1.21:22");
        let default_serial_a =
            product("emu", Some("fuchsia-default-serial-number"), "127.0.0.1:8022");
        let default_serial_b =
            product("emu", Some("fuchsia-default-serial-number"), "127.0.0.1:8023");

        let mut rcs_down = product("down", Some("SER-DOWN"), "192.168.1.25:22");
        rcs_down.rcs_state = RemoteControlState::Down;

        let mut rcs_unknown = product("unknown", Some("SER-UNK"), "192.168.1.26:22");
        rcs_unknown.rcs_state = RemoteControlState::Unknown;

        let mut fastboot = product("fb", Some("SER-FB"), "192.168.1.30:22");
        fastboot.target_state = TargetState::Fastboot;

        let mut no_addr = product("no-addr", Some("SER-NA"), "192.168.1.31:22");
        no_addr.addresses.clear();

        let selected = select_all_targets(vec![
            manual_dup_ip,
            manual_dup_serial,
            rcs_down,
            rcs_unknown,
            fastboot,
            no_addr,
            discovered_dup_ip,
            discovered_dup_serial,
            same_name_other_serial,
            same_name_no_serial,
            default_serial_a,
            default_serial_b,
        ])
        .unwrap();

        let summary: Vec<_> = selected
            .iter()
            .filter_map(RegisteredTarget::from_target_info)
            .map(|t| (t.id, t.address.optional_port_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (Some("SER-10".to_string()), "192.168.1.10".to_string()),
                (Some("SER-S".to_string()), "usb:cid:3".to_string()),
                (Some("SER-20".to_string()), "192.168.1.20".to_string()),
                (None, "192.168.1.21".to_string()),
                (None, "127.0.0.1:8022".to_string()),
                (None, "127.0.0.1:8023".to_string()),
            ]
        );
    }

    #[fuchsia::test]
    fn test_select_all_targets_empty_returns_error() {
        let mut fastboot = product("fb", Some("SER-FB"), "192.168.1.30:22");
        fastboot.target_state = TargetState::Fastboot;
        let mut rcs_down = product("down", Some("SER-DOWN"), "192.168.1.31:22");
        rcs_down.rcs_state = RemoteControlState::Down;

        assert_matches!(
            select_all_targets(vec![fastboot, rcs_down]),
            Err(RegistryError::NoTargetsFound)
        );
        assert_matches!(select_all_targets(vec![]), Err(RegistryError::NoTargetsFound));
    }

    #[fuchsia::test]
    async fn test_set_without_queries_fails() {
        let dir = tempfile::tempdir().unwrap();
        let tool = strict_tool(dir.path(), &[], &[]);
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::new_test(None, &buffers);

        let err = tool.main(writer).await.unwrap_err();

        assert_matches!(err, RegistryError::NoQueries(_));
        assert!(err.to_string().contains("--all"));
    }

    #[fuchsia::test]
    async fn test_set_all_without_ssh_key_fails() {
        let dir = tempfile::tempdir().unwrap();
        let mut tool = strict_tool(dir.path(), &[], &[]);
        tool.cmd.all = true;
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::new_test(None, &buffers);

        let err = tool.main(writer).await.unwrap_err();

        assert_matches!(err, RegistryError::MissingSshPrivKey);
    }

    #[fuchsia::test]
    async fn test_set_all_without_network_skips_ssh_key_check() {
        let dir = tempfile::tempdir().unwrap();
        let mut tool = strict_tool(
            dir.path(),
            &[
                "connectivity.enable_network=false",
                "connectivity.enable_usb=false",
                "connectivity.enable_vsock=false",
                "connectivity.enable_uart=false",
            ],
            &[],
        );
        tool.cmd.all = true;
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::new_test(None, &buffers);

        let err = tool.main(writer).await.unwrap_err();

        assert_matches!(err, RegistryError::NoTargetsFound);
    }

    #[fuchsia::test]
    async fn test_set_without_ssh_key_fails() {
        let dir = tempfile::tempdir().unwrap();
        let tool = strict_tool(dir.path(), &[], &["127.0.0.1:8022"]);
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::new_test(None, &buffers);

        let err = tool.main(writer).await.unwrap_err();

        assert_matches!(err, RegistryError::MissingSshPrivKey);
    }

    #[fuchsia::test]
    async fn test_set_unidentified_address_leaves_registry_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("targets.json");
        std::fs::write(&registry, "[]").unwrap();
        // USB connections are off in this configuration, so the target at this
        // address cannot be reached to identify it.
        // No `ssh.priv` is configured, since a USB address doesn't need one.
        let tool = strict_tool(dir.path(), &[], &["usb:cid:99"]);
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::new_test(Some(Format::Json), &buffers);

        let err = tool.main(writer).await.unwrap_err();

        assert_matches!(&err, RegistryError::Unidentified { query, .. } if query == "usb:cid:99");
        assert_eq!(std::fs::read_to_string(&registry).unwrap(), "[]");
        assert_eq!(buffers.into_stdout_str(), "");
    }

    #[fuchsia::test]
    async fn test_set_rejects_empty_query() {
        let dir = tempfile::tempdir().unwrap();
        let tool = strict_tool(dir.path(), &[], &["id:SERIAL-A", ""]);
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::new_test(None, &buffers);

        let err = tool.main(writer).await.unwrap_err();

        assert_matches!(err, RegistryError::InvalidQuery { query, .. } if query.is_empty());
    }

    #[fuchsia::test]
    fn test_output_formats() {
        let output = SetOutput {
            path: PathBuf::from("/tmp/session/targets.json"),
            targets: vec![
                RegistryEntry {
                    nodename: Some("fuchsia-emulator".to_string()),
                    id: Some("EM-1".to_string()),
                    address: "127.0.0.1:8022".to_string(),
                },
                RegistryEntry { nodename: None, id: None, address: "usb:cid:3".to_string() },
            ],
        };

        assert_eq!(
            output.to_string(),
            "Registered 2 target(s) in /tmp/session/targets.json\n  \
             fuchsia-emulator (id: EM-1) at 127.0.0.1:8022\n  \
             <unknown> (id: <unknown>) at usb:cid:3"
        );
        VerifiedMachineWriter::<SetOutput>::verify_schema(&serde_json::to_value(&output).unwrap())
            .expect("machine output must match its schema");
    }

    #[fuchsia::test]
    fn test_output_escapes_control_characters() {
        let output = SetOutput {
            path: PathBuf::from("/tmp/session/targets.json"),
            targets: vec![RegistryEntry {
                nodename: Some("emu\x1b[31m\nfake".to_string()),
                id: Some("id\r\u{009b}H".to_string()),
                address: "uart:/dev/tty\x07\x7f".to_string(),
            }],
        };
        assert_eq!(
            output.to_string(),
            "Registered 1 target(s) in /tmp/session/targets.json\n  \
             emu\\u{1b}[31m\\nfake (id: id\\r\\u{9b}H) at uart:/dev/tty\\u{7}\\u{7f}"
        );

        let json_val = serde_json::to_value(&output).expect("serialize SetOutput");
        VerifiedMachineWriter::<SetOutput>::verify_schema(&json_val)
            .expect("machine output must match its schema");
        assert_eq!(json_val["targets"][0]["nodename"], "emu\x1b[31m\nfake");
        assert_eq!(json_val["targets"][0]["id"], "id\r\u{009b}H");
        assert_eq!(json_val["targets"][0]["address"], "uart:/dev/tty\x07\x7f");

        let err = ffx_target_registry_common::RegistryError::Unidentified {
            query: "q\x1b[31m".into(),
            reason: "bad\nline".into(),
        };
        assert_eq!(
            err.to_string(),
            "Could not identify the target at 'q\\u{1b}[31m': bad\\nline. The registry was not changed."
        );
    }
}
