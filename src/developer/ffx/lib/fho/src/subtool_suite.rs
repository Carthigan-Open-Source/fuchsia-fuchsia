// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::subtool::{
    MetadataRunner, StandaloneFhoHandler, StandaloneToolCommand, execute_tool_suite,
};
use crate::{FfxMain, FfxTool, FhoEnvironment, TargetNeed, TryFromEnv};
use argh::{ArgsInfo, FromArgs, SubCommand, SubCommands};
use ffx_command::{
    Error, FfxCommandLine, FfxContext, LocalBoxFuture, MetricsSession, Result, ToolRunner,
    ToolSuite, analytics_command, check_strict_constraints, send_enhanced_analytics, user_error,
};
use ffx_config::EnvironmentContext;
use std::future::Future;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use traceable_error::TraceableError;
use writer::ToolIO;

pub(crate) trait SubtoolBox {
    fn name(&self) -> &'static str;
    fn has_schema(&self) -> bool;
    fn target_need(&self) -> TargetNeed;
    fn try_print_schema(
        self: Box<Self>,
        env: FhoEnvironment,
    ) -> LocalBoxFuture<'static, Result<()>>;
    fn run(self: Box<Self>, env: FhoEnvironment) -> LocalBoxFuture<'static, Result<()>>;
}

/// An opaque container for a deferred `FfxTool` returned from
/// [`SubtoolSuite::into_subtool()`] via [`Subtool::new()`].
///
/// The underlying tool is not constructed via `FfxTool::from_env` until
/// execution, so metadata operations like `--schema` do not trigger
/// environment setup or target discovery.
pub struct Subtool(Box<dyn SubtoolBox>);

impl std::fmt::Debug for Subtool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Subtool").field(&self.0.name()).finish()
    }
}

struct TypedSubtool<T: FfxTool> {
    cmd: T::Command,
    _marker: std::marker::PhantomData<fn() -> T>,
}

impl Subtool {
    /// Wraps a parsed subcommand's args into a deferred [`Subtool`] for use inside
    /// [`SubtoolSuite::into_subtool()`].
    pub fn new<T: FfxTool + 'static>(cmd: T::Command) -> Self {
        Self(Box::new(TypedSubtool::<T> { cmd, _marker: std::marker::PhantomData }))
    }
}

impl<T: FfxTool + 'static> SubtoolBox for TypedSubtool<T> {
    fn name(&self) -> &'static str {
        T::Command::COMMAND.name
    }

    fn has_schema(&self) -> bool {
        <<T as FfxMain>::Writer as ToolIO>::has_schema()
    }

    fn target_need(&self) -> TargetNeed {
        T::target_need()
    }

    fn try_print_schema(
        self: Box<Self>,
        env: FhoEnvironment,
    ) -> LocalBoxFuture<'static, Result<()>> {
        Box::pin(async move {
            let mut writer =
                <<T as FfxMain>::Writer as TryFromEnv>::try_from_env(&env).await.bug()?;
            writer.try_print_schema().map_err(|e| e.into())
        })
    }

    fn run(self: Box<Self>, env: FhoEnvironment) -> LocalBoxFuture<'static, Result<()>> {
        Box::pin(async move {
            let writer = <<T as FfxMain>::Writer as TryFromEnv>::try_from_env(&env).await.bug()?;
            let tool = Box::pin(T::from_env(env.clone(), self.cmd)).await?;
            env.update_log_file(tool.log_basename())?;
            tool.main(writer).await.map_err(|e| e.into())
        })
    }
}

/// A trait for implementing a suite of subtools directly on its top-level
/// `argh` command struct:
///
/// ```
/// use fho::{Subtool, SubtoolSuite};
///
/// impl SubtoolSuite for MyCommand {
///     fn into_subtool(self) -> Subtool {
///         match self.subcommand {
///             MySubCommand::Subtool1(cmd) => Subtool::new::<ffx_my_subtool1::MySubtool1>(cmd),
///             MySubCommand::Subtool2(cmd) => Subtool::new::<ffx_my_subtool2::MySubtool2>(cmd),
///             // Nested suites delegate directly:
///             // MySubCommand::Nested(cmd) => cmd.into_subtool(),
///         }
///     }
/// }
/// ```
pub trait SubtoolSuite: FromArgs + SubCommand + ArgsInfo {
    fn into_subtool(self) -> Subtool;

    /// Executes this subtool suite. Prefer invoking [`crate::execute_suite!`] in
    /// `main()` so build-declared subcommand metadata is verified at compile time.
    fn execute_suite() -> impl Future<Output = ()>
    where
        Self: Sized + 'static,
    {
        execute_tool_suite::<SuiteRunner<Self>>()
    }
}

pub(crate) struct SuiteRunner<S> {
    context: EnvironmentContext,
    _marker: std::marker::PhantomData<fn(S) -> ()>,
}

struct SuiteToolRunner {
    env: FhoEnvironment,
    redacted_args: Vec<String>,
    subcommand_chain: Vec<String>,
    enhanced_args: Option<Vec<String>>,
    subtool: Box<dyn SubtoolBox>,
}

impl SuiteToolRunner {
    async fn build<S: SubtoolSuite>(
        context: &EnvironmentContext,
        ffx: FfxCommandLine,
        cmd: S,
    ) -> Result<Box<Self>> {
        let env = FhoEnvironment::new(context, &ffx);
        ffx_diagnostics_analytics_state::set_command_line_context(env.ffx_command(), &cmd);
        let redacted_args = ffx.redact_subcmd(&cmd);
        let subcommand_chain = ffx.redact_subcmd_from_args_info::<S>();
        let subtool = cmd.into_subtool().0;
        // Intentionally skip the per-subcommand target strictness check when
        // `--schema` is set: printing a command's schema never connects to a
        // target, while non-target `--strict` constraints are still verified.
        let target_need = if ffx.global.schema { TargetNeed::None } else { subtool.target_need() };
        check_strict_constraints(&ffx.global, Some(context), target_need)?;
        let enhanced_args = match send_enhanced_analytics().await {
            false => None,
            true => Some(ffx.unredacted_args_for_analytics()),
        };
        Ok(Box::new(Self { env, redacted_args, subcommand_chain, enhanced_args, subtool }))
    }
}

impl ToolRunner for SuiteToolRunner {
    fn run<'a>(self: Box<Self>, metrics: MetricsSession) -> LocalBoxFuture<'a, Result<ExitStatus>>
    where
        Self: 'a,
    {
        Box::pin(async move {
            if !analytics_command(&self.redacted_args.join(" ")) {
                metrics.print_notice(&mut std::io::stderr()).await?;
            }
            let res: Result<ExitStatus> = if self.env.ffx_command().global.schema {
                if self.subtool.has_schema() {
                    self.subtool
                        .try_print_schema(self.env.clone())
                        .await
                        .map(|_| ExitStatus::from_raw(0))
                } else {
                    Err(user_error!("--schema is not supported for this command (subtool)."))
                }
            } else {
                let r = self.subtool.run(self.env.clone()).await;
                match r {
                    Ok(()) => Ok(ExitStatus::from_raw(0)),
                    Err(e) => {
                        log::error!("[{}]: {:?}", e.diagnostic_code(), e);
                        Err(e)
                    }
                }
            };
            let res = metrics
                .command_finished(
                    &res,
                    &self.redacted_args,
                    &self.subcommand_chain,
                    false,
                    self.enhanced_args.as_deref(),
                )
                .await
                .and(res);
            self.env.wrap_main_result(res)
        })
    }
}

impl<S: SubtoolSuite + 'static> ToolSuite for SuiteRunner<S> {
    fn from_env(context: &EnvironmentContext) -> Result<Self> {
        Ok(Self { context: context.clone(), _marker: std::marker::PhantomData })
    }

    fn global_command_list() -> &'static [&'static argh::CommandInfo] {
        StandaloneFhoHandler::<S>::COMMANDS
    }

    fn subcommand_chain(&self, cmd: &FfxCommandLine) -> Vec<String> {
        cmd.redact_subcmd_from_args_info::<S>()
    }

    async fn get_args_info(&self) -> Result<ffx_command::CliArgsInfo> {
        Ok(S::get_args_info().into())
    }

    async fn try_from_args(
        &self,
        ffx: &FfxCommandLine,
    ) -> Result<Option<Box<dyn ToolRunner + '_>>> {
        let args = Vec::from_iter(ffx.global.subcommand.iter().map(String::as_str));
        let command = StandaloneToolCommand::<S>::from_args(&Vec::from_iter(ffx.cmd_iter()), &args)
            .map_err(|err| Error::from_early_exit(&ffx.command, err))?;

        let res: Box<dyn ToolRunner> = match command.subcommand {
            StandaloneFhoHandler::Metadata(cmd) => {
                Box::new(MetadataRunner { cmd, info: S::COMMAND })
            }
            StandaloneFhoHandler::Standalone(suite_cmd) => {
                SuiteToolRunner::build(&self.context, ffx.clone(), suite_cmd).await?
            }
        };
        Ok(Some(res))
    }

    async fn try_runner_from_name(
        &self,
        ffx: &FfxCommandLine,
    ) -> Result<Option<Box<dyn ToolRunner + '_>>> {
        self.try_from_args(ffx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate as fho;
    use crate::adapters::tests::{SIMPLE_CHECK_COUNTER, SimpleCheck, TestWriter};
    use ffx_command::{FfxCommandLine, MetricsSession, ToolSuite};
    use fho_macro::FfxTool;
    use std::cell::Cell;

    thread_local! {
        static SCHEMA_PRINTED: Cell<u32> = const { Cell::new(0) };
        static MAIN_CALLS: Cell<u32> = const { Cell::new(0) };
    }

    fn reset_counters() {
        SIMPLE_CHECK_COUNTER.with(|c| *c.borrow_mut() = 0);
        SCHEMA_PRINTED.with(|c| c.set(0));
        MAIN_CALLS.with(|c| c.set(0));
    }

    struct SchemaWriter;

    impl TryFromEnv for SchemaWriter {
        type Error = std::convert::Infallible;
        async fn try_from_env(_env: &FhoEnvironment) -> std::result::Result<Self, Self::Error> {
            Ok(SchemaWriter)
        }
    }

    impl std::io::Write for SchemaWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl ToolIO for SchemaWriter {
        type OutputItem = String;

        fn has_schema() -> bool {
            true
        }
        fn try_print_schema(&mut self) -> writer::Result<()> {
            SCHEMA_PRINTED.with(|c| c.set(c.get() + 1));
            Ok(())
        }
        fn is_machine(&self) -> bool {
            false
        }
        fn stderr(&mut self) -> &mut (dyn std::io::Write + Send + Sync) {
            self
        }
        fn item(&mut self, _value: &Self::OutputItem) -> writer::Result<()> {
            Ok(())
        }
    }

    struct NeedsTarget;

    impl TryFromEnv for NeedsTarget {
        const TARGET_NEED: TargetNeed = TargetNeed::Required;
        type Error = std::convert::Infallible;
        async fn try_from_env(_env: &FhoEnvironment) -> std::result::Result<Self, Self::Error> {
            Ok(Self)
        }
    }

    struct WrapError;

    impl crate::EnvironmentInterface for WrapError {
        fn wrap_main_errors(&self, err: Error) -> Error {
            ffx_command::user_error!("wrapped: {err}")
        }
    }

    struct RegisterWrap();

    impl crate::CheckEnv for RegisterWrap {
        async fn check_env(self, env: &FhoEnvironment) -> Result<()> {
            env.set_interface(WrapError);
            Ok(())
        }
    }

    #[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
    #[argh(subcommand, name = "with-schema", description = "subcommand with schema")]
    struct WithSchemaCmd {}

    #[derive(FfxTool)]
    #[check(RegisterWrap())]
    #[check(SimpleCheck(false))]
    struct WithSchemaTool {
        #[command]
        _cmd: WithSchemaCmd,
        _target: NeedsTarget,
    }

    impl FfxMain for WithSchemaTool {
        type Writer = SchemaWriter;
        type Error = Error;
        async fn main(self, _writer: Self::Writer) -> Result<()> {
            unreachable!("main should not be called")
        }
    }

    #[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
    #[argh(subcommand, name = "no-schema", description = "subcommand without schema")]
    struct NoSchemaCmd {}

    #[derive(FfxTool)]
    #[check(SimpleCheck(false))]
    struct NoSchemaTool {
        #[command]
        _cmd: NoSchemaCmd,
    }

    impl FfxMain for NoSchemaTool {
        type Writer = TestWriter;
        type Error = Error;
        async fn main(self, _writer: Self::Writer) -> Result<()> {
            unreachable!("main should not be called")
        }
    }

    #[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
    #[argh(subcommand, name = "host-only", description = "host-only subcommand")]
    struct HostOnlyCmd {}

    #[derive(Debug)]
    struct CustomToolError;

    impl From<CustomToolError> for Error {
        fn from(_: CustomToolError) -> Self {
            ffx_command::user_error!("custom error")
        }
    }

    #[derive(FfxTool)]
    #[check(SimpleCheck(true))]
    struct HostOnlyTool {
        #[command]
        _cmd: HostOnlyCmd,
    }

    impl FfxMain for HostOnlyTool {
        type Writer = SchemaWriter;
        type Error = CustomToolError;
        async fn main(self, _writer: Self::Writer) -> std::result::Result<(), CustomToolError> {
            MAIN_CALLS.with(|c| c.set(c.get() + 1));
            Ok(())
        }
    }

    #[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
    #[argh(subcommand)]
    enum TestSubCommand {
        WithSchema(WithSchemaCmd),
        NoSchema(NoSchemaCmd),
        HostOnly(HostOnlyCmd),
    }

    #[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
    #[argh(subcommand, name = "suite", description = "test suite")]
    struct TestSuiteCmd {
        #[argh(subcommand)]
        subcommand: TestSubCommand,
    }

    impl SubtoolSuite for TestSuiteCmd {
        fn into_subtool(self) -> Subtool {
            match self.subcommand {
                TestSubCommand::WithSchema(cmd) => Subtool::new::<WithSchemaTool>(cmd),
                TestSubCommand::NoSchema(cmd) => Subtool::new::<NoSchemaTool>(cmd),
                TestSubCommand::HostOnly(cmd) => Subtool::new::<HostOnlyTool>(cmd),
            }
        }
    }

    #[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
    #[argh(subcommand)]
    enum OuterSubCommand {
        Nested(TestSuiteCmd),
    }

    #[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
    #[argh(subcommand, name = "outer", description = "outer suite")]
    struct OuterSuiteCmd {
        #[argh(subcommand)]
        subcommand: OuterSubCommand,
    }

    impl SubtoolSuite for OuterSuiteCmd {
        fn into_subtool(self) -> Subtool {
            match self.subcommand {
                OuterSubCommand::Nested(cmd) => cmd.into_subtool(),
            }
        }
    }

    async fn run_suite_cmd<S: SubtoolSuite + 'static>(argv: &[&str]) -> Result<()> {
        let config_env = ffx_config::test_init().unwrap();
        let ffx = FfxCommandLine::new(None, argv).unwrap();
        let suite = SuiteRunner::<S>::from_env(&config_env.context).unwrap();
        let runner = suite.try_from_args(&ffx).await?.expect("runner");
        let metrics = MetricsSession::start(&config_env.context).await.unwrap();
        runner.run(metrics).await.map(|_| ())
    }

    async fn run_suite(argv: &[&str]) -> Result<()> {
        run_suite_cmd::<TestSuiteCmd>(argv).await
    }

    #[fuchsia::test]
    async fn schema_skips_subtool_from_env() {
        reset_counters();
        let res = run_suite(&["ffx", "--schema", "suite", "with-schema"]).await;
        assert!(res.is_ok(), "expected --schema to succeed without running from_env: {res:?}");
        assert_eq!(SIMPLE_CHECK_COUNTER.with(|c| *c.borrow()), 0);
        assert_eq!(SCHEMA_PRINTED.with(Cell::get), 1);
    }

    #[fuchsia::test]
    async fn schema_unsupported_skips_subtool_from_env() {
        reset_counters();
        let err = run_suite(&["ffx", "--schema", "suite", "no-schema"]).await.unwrap_err();
        assert!(err.to_string().contains("--schema is not supported"), "unexpected error: {err:?}");
        assert_eq!(SIMPLE_CHECK_COUNTER.with(|c| *c.borrow()), 0);
    }

    #[fuchsia::test]
    async fn normal_run_builds_and_executes_subtool() {
        reset_counters();
        let res = run_suite(&["ffx", "suite", "host-only"]).await;
        assert!(res.is_ok(), "expected normal run to succeed: {res:?}");
        assert_eq!(SIMPLE_CHECK_COUNTER.with(|c| *c.borrow()), 1);
        assert_eq!(MAIN_CALLS.with(Cell::get), 1);
    }

    #[fuchsia::test]
    async fn strict_enforces_subcommand_target_need() {
        reset_counters();
        let config_env = ffx_config::test_init().unwrap();
        let ffx = FfxCommandLine::new(
            None,
            &["ffx", "--strict", "--machine", "json", "-o", "/dev/null", "suite", "with-schema"],
        )
        .unwrap();
        let suite = SuiteRunner::<TestSuiteCmd>::from_env(&config_env.context).unwrap();
        let err = match suite.try_from_args(&ffx).await {
            Ok(_) => panic!("expected strict target check to fail upfront in try_from_args"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("ffx strict requires that the target be explicitly specified"),
            "expected strict target error, got: {err:?}"
        );
        assert_eq!(SIMPLE_CHECK_COUNTER.with(|c| *c.borrow()), 0);

        reset_counters();
        let res = run_suite(&[
            "ffx",
            "--strict",
            "--machine",
            "json",
            "-o",
            "/dev/null",
            "suite",
            "host-only",
        ])
        .await;
        assert!(res.is_ok(), "expected host-only subcommand to pass strict check: {res:?}");
        assert_eq!(SIMPLE_CHECK_COUNTER.with(|c| *c.borrow()), 1);
        assert_eq!(MAIN_CALLS.with(Cell::get), 1);
    }

    #[fuchsia::test]
    async fn metadata_dispatch_writes_suite_metadata() {
        let config_env = ffx_config::test_init().unwrap();
        let tmpdir = tempfile::tempdir().unwrap();
        let output_path = tmpdir.path().join("metadata.json");
        let output_str = output_path.to_str().unwrap();
        let ffx = FfxCommandLine::new(None, &["ffx", "metadata", output_str]).unwrap();
        let suite = SuiteRunner::<TestSuiteCmd>::from_env(&config_env.context).unwrap();
        let runner = suite.try_from_args(&ffx).await.unwrap().expect("metadata runner");
        let metrics = MetricsSession::start(&config_env.context).await.unwrap();
        let status = runner.run(metrics).await.unwrap();
        assert!(status.success());

        let meta: fho_metadata::FhoToolMetadata =
            serde_json::from_reader(std::fs::File::open(output_path).unwrap()).unwrap();
        assert_eq!(
            meta,
            fho_metadata::FhoToolMetadata {
                name: "suite".to_owned(),
                description: "test suite".to_owned(),
                requires_fho: 0,
                fho_details: fho_metadata::FhoDetails::FhoVersion0 { version: fho_metadata::Only },
                build_version: None,
            }
        );
    }

    #[fuchsia::test]
    fn subtool_debug_includes_command_name() {
        let subtool =
            TestSuiteCmd { subcommand: TestSubCommand::HostOnly(HostOnlyCmd {}) }.into_subtool();
        assert_eq!(format!("{subtool:?}"), "Subtool(\"host-only\")");
    }

    #[fuchsia::test]
    async fn strict_schema_skips_target_check() {
        reset_counters();
        let res = run_suite(&[
            "ffx",
            "--strict",
            "--schema",
            "--machine",
            "json",
            "-o",
            "/dev/null",
            "suite",
            "with-schema",
        ])
        .await;
        assert!(res.is_ok(), "expected --strict --schema to skip target check: {res:?}");
        assert_eq!(SIMPLE_CHECK_COUNTER.with(|c| *c.borrow()), 0);
        assert_eq!(SCHEMA_PRINTED.with(Cell::get), 1);

        reset_counters();
        let err = run_suite(&[
            "ffx",
            "--strict",
            "--schema",
            "--machine",
            "json",
            "suite",
            "with-schema",
        ])
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("Log Destination be explicitly specified"),
            "expected non-target strict error, got: {err:?}"
        );
        assert_eq!(SIMPLE_CHECK_COUNTER.with(|c| *c.borrow()), 0);
        assert_eq!(SCHEMA_PRINTED.with(Cell::get), 0);
    }

    #[fuchsia::test]
    async fn from_env_error_is_wrapped_by_run() {
        reset_counters();
        let err = run_suite(&["ffx", "suite", "with-schema"]).await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("wrapped:") && msg.contains("SimpleCheck was false"),
            "expected wrapped setup error from wrap_main_errors, got: {msg:?}"
        );
        assert_eq!(SIMPLE_CHECK_COUNTER.with(|c| *c.borrow()), 1);
    }

    #[fuchsia::test]
    async fn nested_suite_delegation() {
        reset_counters();
        let res = run_suite_cmd::<OuterSuiteCmd>(&["ffx", "outer", "suite", "host-only"]).await;
        assert!(res.is_ok(), "expected nested normal run to succeed: {res:?}");
        assert_eq!(MAIN_CALLS.with(Cell::get), 1);

        reset_counters();
        let res =
            run_suite_cmd::<OuterSuiteCmd>(&["ffx", "--schema", "outer", "suite", "with-schema"])
                .await;
        assert!(res.is_ok(), "expected nested --schema to succeed: {res:?}");
        assert_eq!(SCHEMA_PRINTED.with(Cell::get), 1);

        reset_counters();
        let err = run_suite_cmd::<OuterSuiteCmd>(&[
            "ffx",
            "--strict",
            "--machine",
            "json",
            "-o",
            "/dev/null",
            "outer",
            "suite",
            "with-schema",
        ])
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("ffx strict requires that the target be explicitly specified"),
            "expected nested strict target error, got: {err:?}"
        );
    }
}
