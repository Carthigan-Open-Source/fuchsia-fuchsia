// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use discovery::{DiscoverySources, TargetEvent};
use ffx_config::EnvironmentContext;
use ffx_target::{TargetInfo, TargetInfoQuery};
use ffx_target_registry_common::{RegistryEntry, RegistryError, parse_query};
use ffx_target_registry_watch_args::WatchCommand;
use ffx_writer::VerifiedMachineWriter;
use fho::{FfxMain, FfxTool};
use futures::{Stream, StreamExt as _};
use schemars::JsonSchema;
use serde::Serialize;
use std::fmt;
use std::path::PathBuf;

/// One line of `ffx target registry watch` output.
#[derive(Debug, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WatchOutput {
    /// `watch` started keeping the registry current.
    Watching {
        /// The registry file being kept current.
        path: PathBuf,
        /// The queries whose targets are kept registered.
        queries: Vec<String>,
    },
    /// `watch` added or updated an entry.
    Registered(RegistryEntry),
}

impl fmt::Display for WatchOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Watching { path, queries } => {
                write!(f, "Keeping {} current for {}", path.display(), queries.join(", "))
            }
            Self::Registered(target) => write!(f, "Registered {target}"),
        }
    }
}

#[derive(FfxTool)]
#[target(None)]
#[main_error(RegistryError)]
pub struct WatchTool {
    #[command]
    cmd: WatchCommand,
    context: EnvironmentContext,
}

fho::embedded_plugin!(WatchTool, RegistryError);

impl FfxMain for WatchTool {
    type Error = RegistryError;

    type Writer = VerifiedMachineWriter<WatchOutput>;

    async fn main(self, mut writer: Self::Writer) -> Result<(), RegistryError> {
        self.watch(&mut writer).await
    }
}

impl WatchTool {
    // Keeps the registry current for the command's queries until discovery stops.
    async fn watch(&self, writer: &mut <Self as FfxMain>::Writer) -> Result<(), RegistryError> {
        let cmd = &self.cmd;
        let queries = parse_watch_queries(&cmd.queries)?;
        let path = ffx_target::targets_file_path(&self.context)
            .map_err(|e| RegistryError::Write(e.into()))?;
        // Manual targets never change address, and the manual-target watcher never ends,
        // which would keep discovery running after every other source had stopped.
        let discovery = ffx_target::build_discovery_builder_common(&self.context)
            .without_source(DiscoverySources::MANUAL)
            .with_timeout_msecs(None)
            .with_short_circuit(false)
            .build(&self.context);
        let events = discovery
            .discovery_stream(TargetInfoQuery::First)
            .map_err(|e| RegistryError::Discovery(e.into()))?;
        let started = WatchOutput::Watching { path, queries: cmd.queries.clone() };
        writer.machine_or(&started, &started)?;
        self.register_sightings(events, &queries, writer).await
    }

    // Records each target in `events` that matches one of `queries`, printing each change to
    // the registry. Returns an error when `events` ends.
    async fn register_sightings(
        &self,
        events: impl Stream<Item = TargetEvent>,
        queries: &[TargetInfoQuery],
        writer: &mut <Self as FfxMain>::Writer,
    ) -> Result<(), RegistryError> {
        let mut events = std::pin::pin!(events);
        while let Some(event) = events.next().await {
            let TargetEvent::Added(handle) = event else { continue };
            let info = TargetInfo::from(handle);
            if !queries.iter().any(|query| info.match_query(query)) {
                continue;
            }
            if let Some(entry) = ffx_target::upsert_registered_target(&self.context, &info)
                .map_err(RegistryError::Write)?
            {
                let output = WatchOutput::Registered(RegistryEntry::from(&entry));
                writer.machine_or(&output, &output)?;
            }
        }
        Err(RegistryError::DiscoveryEnded)
    }
}

// Parses `watch` queries, which must be serial numbers or nodenames.
fn parse_watch_queries(queries: &[String]) -> Result<Vec<TargetInfoQuery>, RegistryError> {
    if queries.is_empty() {
        return Err(RegistryError::NoQueries(
            "Pass a serial number (`id:<serial>`) or nodename for each target to watch.",
        ));
    }
    queries
        .iter()
        .map(|query| {
            let parsed = parse_query(query)?;
            if parsed.get_target_addr().is_some() {
                return Err(RegistryError::AddressQuery(query.clone()));
            }
            Ok(parsed)
        })
        .collect()
}

#[cfg(test)]
mod test {
    use super::*;
    use assert_matches::assert_matches;
    use ffx_config::environment::ExecutableKind;
    use ffx_target::RegisteredTarget;
    use ffx_writer::{Format, TestBuffers};

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    // Returns a strict-mode tool that runs `registry watch` with `queries`,
    // configured with `shared_data`.
    fn watch_tool(shared_data: &std::path::Path, queries: &[&str]) -> WatchTool {
        let settings = vec![format!("shared_data={}", shared_data.display())];
        let runtime_args = ffx_config::runtime::populate_runtime(&settings, None).unwrap();
        let context = EnvironmentContext::strict(ExecutableKind::Test, runtime_args).unwrap();
        WatchTool { cmd: WatchCommand { queries: strings(queries) }, context }
    }

    // Returns the event discovery sends when it sees a running target.
    fn added(nodename: &str, serial: &str, addr: &str) -> TargetEvent {
        TargetEvent::Added(discovery::TargetHandle {
            node_name: Some(nodename.to_string()),
            state: discovery::TargetState::Product {
                addrs: vec![addr.parse().unwrap()],
                serial: Some(serial.to_string()),
            },
            manual: false,
        })
    }

    #[fuchsia::test]
    fn test_output_formats() {
        let watching = WatchOutput::Watching {
            path: PathBuf::from("/tmp/session/targets.json"),
            queries: strings(&["id:EM-1", "fuchsia-emulator"]),
        };
        let registered = WatchOutput::Registered(RegistryEntry {
            nodename: Some("fuchsia-emulator".to_string()),
            id: Some("EM-1".to_string()),
            address: "127.0.0.1:8022".to_string(),
        });

        assert_eq!(
            watching.to_string(),
            "Keeping /tmp/session/targets.json current for id:EM-1, fuchsia-emulator"
        );
        assert_eq!(
            registered.to_string(),
            "Registered fuchsia-emulator (id: EM-1) at 127.0.0.1:8022"
        );
        for output in [&watching, &registered] {
            VerifiedMachineWriter::<WatchOutput>::verify_schema(
                &serde_json::to_value(output).unwrap(),
            )
            .expect("machine output must match its schema");
        }
    }

    #[fuchsia::test]
    fn test_parse_watch_queries() {
        assert_eq!(
            parse_watch_queries(&strings(&["id:SERIAL-A", "fuchsia-emulator"])).unwrap(),
            vec![
                TargetInfoQuery::Id("SERIAL-A".to_string()),
                TargetInfoQuery::NodenameOrId("fuchsia-emulator".to_string()),
            ]
        );
        let empty_err = parse_watch_queries(&[]).unwrap_err();
        assert_matches!(empty_err, RegistryError::NoQueries(_));
        assert!(!empty_err.to_string().contains("--all"));
        for address in ["127.0.0.1:8022", "usb:cid:3"] {
            let err = parse_watch_queries(&strings(&["id:SERIAL-A", address])).unwrap_err();
            assert_matches!(err, RegistryError::AddressQuery(q) if q == address);
        }
    }

    #[fuchsia::test]
    async fn test_watch_records_matching_targets_and_reports_changes() {
        let dir = tempfile::tempdir().unwrap();
        let tool = watch_tool(dir.path(), &["id:SERIAL-A"]);
        let queries = parse_watch_queries(&strings(&["id:SERIAL-A"])).unwrap();
        let fastboot = TargetEvent::Added(discovery::TargetHandle {
            node_name: None,
            state: discovery::TargetState::Fastboot(discovery::FastbootTargetState {
                serial_number: "SERIAL-A".to_string(),
                connection_state: discovery::FastbootConnectionState::Usb,
            }),
            manual: false,
        });
        let events = futures::stream::iter([
            added("a", "SERIAL-A", "127.0.0.1:8022"),
            // Not one of the queries.
            added("b", "SERIAL-B", "127.0.0.1:8023"),
            // Seen again at the same address: nothing to report.
            added("a", "SERIAL-A", "127.0.0.1:8022"),
            // In the bootloader: the entry keeps its address.
            fastboot,
            // Back with a new address, as after a reboot.
            added("a", "SERIAL-A", "127.0.0.1:9000"),
        ]);
        let buffers = TestBuffers::default();
        let mut writer = VerifiedMachineWriter::new_test(None, &buffers);

        let err = tool.register_sightings(events, &queries, &mut writer).await.unwrap_err();

        assert_matches!(err, RegistryError::DiscoveryEnded);
        assert_eq!(
            buffers.into_stdout_str(),
            "Registered a (id: SERIAL-A) at 127.0.0.1:8022\n\
             Registered a (id: SERIAL-A) at 127.0.0.1:9000\n"
        );
        let saved: Vec<RegisteredTarget> = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("targets.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].address, "127.0.0.1:9000".parse().unwrap());
    }

    #[fuchsia::test]
    async fn test_watch_keeps_entries_it_does_not_see() {
        let dir = tempfile::tempdir().unwrap();
        // Registered earlier, for example by `registry set`.
        std::fs::write(
            dir.path().join("targets.json"),
            r#"[{"nodename":"other","id":"SERIAL-X","address":"127.0.0.1:7000"}]"#,
        )
        .unwrap();
        let tool = watch_tool(dir.path(), &["a"]);
        let queries = parse_watch_queries(&strings(&["a"])).unwrap();
        let events = futures::stream::iter([added("a", "SERIAL-A", "127.0.0.1:8022")]);
        let buffers = TestBuffers::default();
        let mut writer = VerifiedMachineWriter::new_test(Some(Format::Json), &buffers);

        let err = tool.register_sightings(events, &queries, &mut writer).await.unwrap_err();

        assert_matches!(err, RegistryError::DiscoveryEnded);

        let saved: Vec<RegisteredTarget> = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("targets.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].id.as_deref(), Some("SERIAL-X"));
        let line: serde_json::Value = serde_json::from_str(&buffers.into_stdout_str()).unwrap();
        assert_eq!(line["registered"]["id"], "SERIAL-A");
        VerifiedMachineWriter::<WatchOutput>::verify_schema(&line)
            .expect("machine output must match its schema");
    }

    #[fuchsia::test]
    async fn test_watch_rejects_address_before_watching() {
        let dir = tempfile::tempdir().unwrap();
        let tool = watch_tool(dir.path(), &["127.0.0.1:8022"]);
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::new_test(None, &buffers);

        let err = tool.main(writer).await.unwrap_err();

        assert_matches!(err, RegistryError::AddressQuery(_));
        assert_eq!(buffers.into_stdout_str(), "");
    }

    #[fuchsia::test]
    async fn test_watch_allows_non_strict() {
        let env = ffx_config::test_init().unwrap();
        let tool = WatchTool {
            cmd: WatchCommand { queries: strings(&["127.0.0.1:8022"]) },
            context: env.context.clone(),
        };
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::new_test(None, &buffers);

        let err = tool.main(writer).await.unwrap_err();

        assert_matches!(err, RegistryError::AddressQuery(_));
    }
}
