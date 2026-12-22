// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::tests::utils::{
    inspect_accessor_data, make_inspect_with_length, make_inspects, make_inspects_for_lifecycle,
    setup_fake_archive_accessor, setup_fake_rcs,
};
use crate::{InspectTool, run_command};
use errors::ResultExt as _;
use fdomain_fuchsia_diagnostics::{ClientSelectorConfiguration, SelectorArgument};
use ffx_writer::{Format, TestBuffers, VerifiedMachineWriter};
use iquery_fdomain::commands::ShowCommand;

#[fuchsia::test]
async fn test_show_no_parameters() {
    let test_buffers = TestBuffers::default();
    let mut writer = VerifiedMachineWriter::new_test(Some(Format::Json), &test_buffers);
    let cmd = ShowCommand { data: vec![], selectors: vec![], accessor: None, name: None };
    let mut inspects = make_inspects();
    let inspect_data =
        inspect_accessor_data(ClientSelectorConfiguration::SelectAll(true), inspects.clone());
    let client = fdomain_local::local_client_empty();
    let rcs_proxy = setup_fake_rcs(client.clone(), vec![]);
    let accessor_proxy = setup_fake_archive_accessor(client, vec![inspect_data]);
    run_command(rcs_proxy, accessor_proxy, ShowCommand::from(cmd), &mut writer).await.unwrap();

    inspects.sort_by(|a, b| a.moniker.cmp(&b.moniker));
    let expected = serde_json::to_string(&inspects).unwrap();
    let output = test_buffers.into_stdout_str();
    assert_eq!(output.trim_end(), expected);
}

#[fuchsia::test]
async fn test_show_unknown_component_search() {
    let test_buffers = TestBuffers::default();
    let mut writer = VerifiedMachineWriter::new_test(Some(Format::Json), &test_buffers);
    let cmd = ShowCommand {
        data: vec![],
        selectors: vec!["some-bad-moniker".to_string()],
        accessor: None,
        name: None,
    };
    let lifecycle_data = inspect_accessor_data(
        ClientSelectorConfiguration::SelectAll(true),
        make_inspects_for_lifecycle(),
    );
    let inspects = make_inspects();
    let inspect_data =
        inspect_accessor_data(ClientSelectorConfiguration::SelectAll(true), inspects.clone());
    let client = fdomain_local::local_client_empty();
    let rcs_proxy = setup_fake_rcs(client.clone(), vec![]);
    let accessor_proxy = setup_fake_archive_accessor(client, vec![lifecycle_data, inspect_data]);
    assert!(
        run_command(rcs_proxy, accessor_proxy, ShowCommand::from(cmd), &mut writer)
            .await
            .unwrap_err()
            .ffx_error()
            .is_some()
    );
}

#[fuchsia::test]
async fn test_show_unknown_manifest() {
    let test_buffers = TestBuffers::default();
    let mut writer = VerifiedMachineWriter::new_test(Some(Format::Json), &test_buffers);
    let cmd = ShowCommand {
        data: vec![],
        selectors: vec!["some-bad-moniker".to_string()],
        accessor: None,
        name: None,
    };
    let lifecycle_data = inspect_accessor_data(
        ClientSelectorConfiguration::SelectAll(true),
        make_inspects_for_lifecycle(),
    );
    let inspects = make_inspects();
    let inspect_data =
        inspect_accessor_data(ClientSelectorConfiguration::SelectAll(true), inspects.clone());
    let client = fdomain_local::local_client_empty();
    let rcs_proxy = setup_fake_rcs(client.clone(), vec![]);
    let accessor_proxy = setup_fake_archive_accessor(client, vec![lifecycle_data, inspect_data]);
    assert!(
        run_command(rcs_proxy, accessor_proxy, ShowCommand::from(cmd), &mut writer)
            .await
            .unwrap_err()
            .ffx_error()
            .is_some()
    );
}

#[fuchsia::test]
async fn test_show_with_component_search() {
    let test_buffers = TestBuffers::default();
    let mut writer = VerifiedMachineWriter::new_test(Some(Format::Json), &test_buffers);
    let cmd = ShowCommand {
        selectors: vec!["moniker1".to_string()],
        accessor: None,
        name: None,
        data: vec![],
    };
    let lifecycle_data = inspect_accessor_data(
        ClientSelectorConfiguration::SelectAll(true),
        make_inspects_for_lifecycle(),
    );
    let mut inspects = vec![
        make_inspect_with_length("test/moniker1", 1, 20),
        make_inspect_with_length("test/moniker1", 3, 10),
        make_inspect_with_length("test/moniker1", 6, 30),
    ];
    let inspect_data = inspect_accessor_data(
        ClientSelectorConfiguration::Selectors(vec![SelectorArgument::StructuredSelector(
            selectors::parse_verbose("test/moniker1:[...]root").unwrap(),
        )]),
        inspects.clone(),
    );
    let client = fdomain_local::local_client_empty();
    let rcs_proxy = setup_fake_rcs(client.clone(), vec!["test/moniker1"]);
    let accessor_proxy = setup_fake_archive_accessor(client, vec![lifecycle_data, inspect_data]);
    run_command(rcs_proxy, accessor_proxy, ShowCommand::from(cmd), &mut writer).await.unwrap();

    inspects.sort_by(|a, b| a.moniker.cmp(&b.moniker));
    let expected = serde_json::to_string(&inspects).unwrap();
    let output = test_buffers.into_stdout_str();
    assert_eq!(output.trim_end(), expected);
}

#[fuchsia::test]
async fn test_show_with_manifest_that_exists() {
    let test_buffers = TestBuffers::default();
    let mut writer = VerifiedMachineWriter::new_test(Some(Format::Json), &test_buffers);
    let cmd = ShowCommand {
        selectors: vec!["moniker1".to_string()],
        accessor: None,
        name: None,
        data: vec![],
    };
    let lifecycle_data = inspect_accessor_data(
        ClientSelectorConfiguration::SelectAll(true),
        make_inspects_for_lifecycle(),
    );
    let mut inspects = vec![
        make_inspect_with_length("test/moniker1", 1, 20),
        make_inspect_with_length("test/moniker1", 3, 10),
        make_inspect_with_length("test/moniker1", 6, 30),
    ];
    let inspect_data = inspect_accessor_data(
        ClientSelectorConfiguration::Selectors(vec![SelectorArgument::StructuredSelector(
            selectors::parse_verbose("test/moniker1:[...]root").unwrap(),
        )]),
        inspects.clone(),
    );
    let client = fdomain_local::local_client_empty();
    let rcs_proxy = setup_fake_rcs(client.clone(), vec!["test/moniker1"]);
    let accessor_proxy = setup_fake_archive_accessor(client, vec![lifecycle_data, inspect_data]);
    run_command(rcs_proxy, accessor_proxy, ShowCommand::from(cmd), &mut writer).await.unwrap();

    inspects.sort_by(|a, b| a.moniker.cmp(&b.moniker));
    let expected = serde_json::to_string(&inspects).unwrap();
    let output = test_buffers.into_stdout_str();
    assert_eq!(output.trim_end(), expected);
}

#[fuchsia::test]
async fn test_show_with_selectors_with_no_data() {
    let test_buffers = TestBuffers::default();
    let mut writer = VerifiedMachineWriter::new_test(Some(Format::Json), &test_buffers);
    let cmd = ShowCommand {
        data: vec![],
        name: None,
        selectors: vec![String::from("test/moniker1:name:hello_not_real")],
        accessor: None,
    };
    let lifecycle_data = inspect_accessor_data(
        ClientSelectorConfiguration::SelectAll(true),
        make_inspects_for_lifecycle(),
    );
    let inspect_data = inspect_accessor_data(
        ClientSelectorConfiguration::Selectors(vec![SelectorArgument::StructuredSelector(
            selectors::parse_verbose("test/moniker1:[...]name:hello_not_real").unwrap(),
        )]),
        vec![],
    );
    let client = fdomain_local::local_client_empty();
    let rcs_proxy = setup_fake_rcs(client.clone(), vec![]);
    let accessor_proxy = setup_fake_archive_accessor(client, vec![lifecycle_data, inspect_data]);
    run_command(rcs_proxy, accessor_proxy, ShowCommand::from(cmd), &mut writer).await.unwrap();

    let expected = String::from("[]");
    let output = test_buffers.into_stdout_str();
    assert_eq!(output.trim_end(), expected);
}

#[fuchsia::test]
async fn test_show_with_selectors_with_data() {
    let test_buffers = TestBuffers::default();
    let mut writer = VerifiedMachineWriter::new_test(Some(Format::Json), &test_buffers);
    let cmd = ShowCommand {
        data: vec![],
        name: None,
        selectors: vec![String::from("test/moniker1:name:hello_6")],
        accessor: None,
    };
    let lifecycle_data = inspect_accessor_data(
        ClientSelectorConfiguration::SelectAll(true),
        make_inspects_for_lifecycle(),
    );
    let mut inspects = vec![make_inspect_with_length("test/moniker1", 6, 30)];
    let inspect_data = inspect_accessor_data(
        ClientSelectorConfiguration::Selectors(vec![SelectorArgument::StructuredSelector(
            selectors::parse_verbose("test/moniker1:[...]name:hello_6").unwrap(),
        )]),
        inspects.clone(),
    );
    let client = fdomain_local::local_client_empty();
    let rcs_proxy = setup_fake_rcs(client.clone(), vec![]);
    let accessor_proxy = setup_fake_archive_accessor(client, vec![lifecycle_data, inspect_data]);
    run_command(rcs_proxy, accessor_proxy, ShowCommand::from(cmd), &mut writer).await.unwrap();

    inspects.sort_by(|a, b| a.moniker.cmp(&b.moniker));
    let expected = serde_json::to_string(&inspects).unwrap();
    let output = test_buffers.into_stdout_str();
    assert_eq!(output.trim_end(), expected);
}

#[fuchsia::test]
async fn test_schema() {
    let test_buffers = TestBuffers::default();
    let mut writer = VerifiedMachineWriter::new_test(Some(Format::Json), &test_buffers);
    let cmd = ShowCommand {
        data: vec![],
        name: None,
        selectors: vec![String::from("test/moniker1:name:hello_6")],
        accessor: None,
    };
    let lifecycle_data = inspect_accessor_data(
        ClientSelectorConfiguration::SelectAll(true),
        make_inspects_for_lifecycle(),
    );
    let inspects = vec![make_inspect_with_length("test/moniker1", 6, 30)];
    let inspect_data = inspect_accessor_data(
        ClientSelectorConfiguration::Selectors(vec![SelectorArgument::StructuredSelector(
            selectors::parse_verbose("test/moniker1:[...]name:hello_6").unwrap(),
        )]),
        inspects.clone(),
    );
    let client = fdomain_local::local_client_empty();
    let rcs_proxy = setup_fake_rcs(client.clone(), vec![]);
    let accessor_proxy = setup_fake_archive_accessor(client, vec![lifecycle_data, inspect_data]);
    run_command(rcs_proxy, accessor_proxy, ShowCommand::from(cmd), &mut writer).await.unwrap();

    let output = test_buffers.into_stdout_str();
    let json = serde_json::from_str(&output).unwrap();
    <InspectTool as fho::FfxMain>::Writer::verify_schema(&json).unwrap();
}

#[fuchsia::test]
async fn test_show_text_sanitizes_terminal_control_sequences() {
    use diagnostics_data::{
        DiagnosticsHierarchy, InspectDataBuilder, InspectError, InspectHandleName, Property,
        Timestamp,
    };
    use diagnostics_hierarchy::{ArrayContent, ExponentialHistogram, LinearHistogram};

    let long_list = vec![
        "long_csi_\x1b[2J\x1b[H_padding_012345678901234567890123456789".to_string(),
        "long_osc_\x1b]52;c;YWJj\x07_padding_012345678901234567890123456789".to_string(),
        "long_c1_\u{009b}31m\u{009d}0;pwn\u{009c}_padding_01234567890123456789".to_string(),
    ];
    let hierarchy = DiagnosticsHierarchy::new(
        "root\x1b[31m",
        vec![
            Property::String(
                "evil\x1b[2J_prop".to_string(),
                "csi\x1b[31m_osc\x1b]52;c;YWJj\x07_st\x1b]0;x\x1b\\\r\n\t\x08\0\x7f\u{009b}2J\u{009d}0;y\u{009c}".to_string(),
            ),
            Property::Int("int\x1b[1A".to_string(), -42),
            Property::Uint("uint\u{009b}32m".to_string(), 7),
            Property::Double("dbl\x07".to_string(), 1.5),
            Property::Bool("bool\r\n".to_string(), true),
            Property::IntArray("arr\x1b[34m".to_string(), ArrayContent::Values(vec![1, 2])),
            Property::UintArray(
                "lin\u{009b}35m".to_string(),
                ArrayContent::LinearHistogram(LinearHistogram {
                    floor: 0,
                    step: 10,
                    counts: vec![0, 1, 0],
                    indexes: None,
                    size: 3,
                }),
            ),
            Property::DoubleArray(
                "exp\x1b]0;h\x07".to_string(),
                ArrayContent::ExponentialHistogram(ExponentialHistogram {
                    floor: 1.0,
                    initial_step: 2.0,
                    step_multiplier: 2.0,
                    counts: vec![0.0, 1.0, 0.0],
                    indexes: None,
                    size: 3,
                }),
            ),
            Property::StringList(
                "short_list\x1b[32m".to_string(),
                vec!["a\x1b[31mb".to_string(), "c\u{009b}2Jd".to_string()],
            ),
            Property::StringList("long_list\u{009d}0;l\x07".to_string(), long_list),
            Property::Bytes(
                "bin\x1b[33m".to_string(),
                b"\x1b[31m\xc2\x9b31m\xc2\x9d0;pwn\xc2\x9c".to_vec(),
            ),
            Property::String("benign".to_string(), "hello こんにちは 🚀".to_string()),
        ],
        vec![DiagnosticsHierarchy::new("child\u{009b}2J\r\nfake = injected", vec![], vec![])],
    );
    let malicious = InspectDataBuilder::new(
        "test/moniker1".try_into().unwrap(),
        "fuchsia-pkg://evil\x1b[31m#meta/app.cm",
        Timestamp::from_nanos(100),
    )
    .with_name(InspectHandleName::name("tree\x1b]0;title\x07"))
    .with_errors(vec![InspectError { message: "err\u{009b}2J".to_string() }])
    .with_hierarchy(hierarchy)
    .build();

    let test_buffers = TestBuffers::default();
    let mut writer = VerifiedMachineWriter::new_test(None, &test_buffers);
    let cmd = ShowCommand { data: vec![], selectors: vec![], accessor: None, name: None };
    let inspect_data = inspect_accessor_data(
        ClientSelectorConfiguration::SelectAll(true),
        vec![malicious.clone()],
    );
    let client = fdomain_local::local_client_empty();
    let rcs_proxy = setup_fake_rcs(client.clone(), vec![]);
    let accessor_proxy = setup_fake_archive_accessor(client, vec![inspect_data]);
    run_command(rcs_proxy, accessor_proxy, cmd, &mut writer).await.unwrap();

    let output = test_buffers.into_stdout_str();
    for c in output.chars() {
        if c == '\n' || c == '\t' {
            continue;
        }
        assert!(
            !c.is_control(),
            "found raw control character {c:?} (U+{:04X}) in show text output:\n{output}",
            c as u32
        );
    }
    assert!(output.contains("name = tree\\u{1b}]0;title\\u{7}"));
    assert!(output.contains("errors = err\\u{9b}2J"));
    assert!(output.contains("component_url = fuchsia-pkg://evil\\u{1b}[31m#meta/app.cm"));
    assert!(output.contains("root\\u{1b}[31m:"));
    assert!(output.contains(
        r#"evil\u{1b}[2J_prop = csi\u{1b}[31m_osc\u{1b}]52;c;YWJj\u{7}_st\u{1b}]0;x\u{1b}\\r\n\t\u{8}\u{0}\u{7f}\u{9b}2J\u{9d}0;y\u{9c}"#
    ));
    assert!(output.contains("int\\u{1b}[1A = -42"));
    assert!(output.contains("uint\\u{9b}32m = 7"));
    assert!(output.contains("dbl\\u{7} = 1.500000"));
    assert!(output.contains("bool\\r\\n = true"));
    assert!(output.contains("arr\\u{1b}[34m = [1, 2]"));
    assert!(output.contains("lin\\u{9b}35m:"));
    assert!(output.contains("exp\\u{1b}]0;h\\u{7}:"));
    assert!(output.contains("short_list\\u{1b}[32m = [\"a\\u{1b}[31mb\", \"c\\u{9b}2Jd\"]"));
    assert!(output.contains("long_list\\u{9d}0;l\\u{7} = ["));
    assert!(
        output.contains("\"long_c1_\\u{9b}31m\\u{9d}0;pwn\\u{9c}_padding_01234567890123456789\",")
    );
    assert!(output.contains("bin\\u{1b}[33m = Binary:"));
    assert!(output.contains("benign = hello こんにちは 🚀"));
    assert!(output.contains("child\\u{9b}2J\\r\\nfake = injected:"));

    // Also verify text_formatter::format, filename metadata, and FuzzyMatchErrorWrapper directly.
    let data_filename = InspectDataBuilder::new(
        "test/moniker1".try_into().unwrap(),
        "test-url",
        Timestamp::from_nanos(42),
    )
    .with_name(InspectHandleName::filename("file\x1b[2J.inspect"))
    .build();
    let mut filename_buf = String::new();
    iquery_fdomain::text_formatter::output_schema(&mut filename_buf, &data_filename).unwrap();
    assert!(!filename_buf.contains('\x1b'));
    assert!(filename_buf.contains("filename = file\\u{1b}[2J.inspect"));

    let mut format_buf = String::new();
    iquery_fdomain::text_formatter::format(
        &mut format_buf,
        "path\x1b[31m/moniker\u{009d}0;x\u{009c}",
        DiagnosticsHierarchy::new("root", vec![], vec![]),
    )
    .unwrap();
    assert!(!format_buf.contains('\x1b'));
    assert!(!format_buf.contains('\u{009d}'));
    assert!(format_buf.contains("path\\u{1b}[31m/moniker\\u{9d}0;x\\u{9c}:"));

    let fuzzy_err = iquery_fdomain::types::FuzzyMatchErrorWrapper(vec![
        "core/evil\x1b[31m\u{009b}2J".to_string(),
    ])
    .to_string();
    assert!(!fuzzy_err.contains('\x1b'));
    assert!(!fuzzy_err.contains('\u{009b}'));
    assert_eq!(fuzzy_err, "core/evil\\u{1b}[31m\\u{9b}2J\n");

    // Verify JSON machine output remains valid and lossless.
    let json_buffers = TestBuffers::default();
    let mut json_writer = VerifiedMachineWriter::new_test(Some(Format::Json), &json_buffers);
    let json_cmd = ShowCommand { data: vec![], selectors: vec![], accessor: None, name: None };
    let json_inspect_data =
        inspect_accessor_data(ClientSelectorConfiguration::SelectAll(true), vec![malicious]);
    let client = fdomain_local::local_client_empty();
    let rcs_proxy = setup_fake_rcs(client.clone(), vec![]);
    let accessor_proxy = setup_fake_archive_accessor(client, vec![json_inspect_data]);
    run_command(rcs_proxy, accessor_proxy, json_cmd, &mut json_writer).await.unwrap();

    let json_output = json_buffers.into_stdout_str();
    let parsed: serde_json::Value = serde_json::from_str(&json_output).unwrap();
    assert_eq!(parsed[0]["payload"]["root\x1b[31m"]["benign"], "hello こんにちは 🚀");
}

struct FailingWriter(std::io::ErrorKind);

impl std::io::Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(self.0, "simulated write failure"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::new(self.0, "simulated flush failure"))
    }
}

#[fuchsia::test]
async fn test_show_broken_pipe_exits_141_text_and_machine() {
    for format in [None, Some(Format::Json)] {
        let mut writer = VerifiedMachineWriter::new_buffers(
            format,
            FailingWriter(std::io::ErrorKind::BrokenPipe),
            Vec::new(),
        );
        let cmd = ShowCommand { data: vec![], selectors: vec![], accessor: None, name: None };
        let inspect_data = inspect_accessor_data(
            ClientSelectorConfiguration::SelectAll(true),
            vec![make_inspect_with_length("test/moniker1", 1, 10)],
        );
        let client = fdomain_local::local_client_empty();
        let rcs_proxy = setup_fake_rcs(client.clone(), vec![]);
        let accessor_proxy = setup_fake_archive_accessor(client, vec![inspect_data]);

        let err = run_command(rcs_proxy, accessor_proxy, cmd, &mut writer)
            .await
            .expect_err("expected BrokenPipe error");
        assert!(
            matches!(fho::Error::from(err), fho::Error::ExitWithCode(141)),
            "expected ExitWithCode(141) for format={format:?}"
        );
    }
}

#[fuchsia::test]
async fn test_show_non_broken_pipe_write_error_propagates() {
    for format in [None, Some(Format::Json)] {
        let mut writer = VerifiedMachineWriter::new_buffers(
            format,
            FailingWriter(std::io::ErrorKind::PermissionDenied),
            Vec::new(),
        );
        let cmd = ShowCommand { data: vec![], selectors: vec![], accessor: None, name: None };
        let inspect_data = inspect_accessor_data(
            ClientSelectorConfiguration::SelectAll(true),
            vec![make_inspect_with_length("test/moniker1", 1, 10)],
        );
        let client = fdomain_local::local_client_empty();
        let rcs_proxy = setup_fake_rcs(client.clone(), vec![]);
        let accessor_proxy = setup_fake_archive_accessor(client, vec![inspect_data]);

        let err = run_command(rcs_proxy, accessor_proxy, cmd, &mut writer)
            .await
            .expect_err("expected write error");
        assert!(
            matches!(
                err.downcast_ref::<ffx_writer::Error>(),
                Some(ffx_writer::Error::Io(io_err))
                    if io_err.kind() == std::io::ErrorKind::PermissionDenied
            ),
            "expected ffx_writer::Error::Io(PermissionDenied) for format={format:?}, got {err:?}"
        );
        assert!(
            matches!(fho::Error::from(err), fho::Error::Unexpected(_)),
            "expected fho::Error::Unexpected for format={format:?}"
        );
    }
}
