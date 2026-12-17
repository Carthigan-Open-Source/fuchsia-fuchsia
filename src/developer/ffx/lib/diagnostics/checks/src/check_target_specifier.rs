// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use discovery::query::TargetInfoQuery;
use ffx_config::EnvironmentContext;
use ffx_diagnostics::{Check, CheckFut, Notifier};
use std::marker::PhantomData;

#[derive(thiserror::Error, Debug)]
enum TargetSpecifierError {
    #[error(
        "No target specified in strict mode. Pass a target via '-t <target>' / '--target <target>'."
    )]
    MissingTargetInStrictMode,
    #[error("Invalid target specifier")]
    InvalidQuery(#[from] discovery::error::Error),
}

pub struct GetTargetSpecifier<'a, N>(pub(crate) &'a EnvironmentContext, pub(crate) PhantomData<N>);

impl<'a, N> GetTargetSpecifier<'a, N> {
    pub fn new(ctx: &'a EnvironmentContext) -> Self {
        Self(ctx, Default::default())
    }
}

impl<N> Check for GetTargetSpecifier<'_, N>
where
    N: Notifier + Sized,
{
    type Input = ();
    type Output = TargetInfoQuery;
    type Notifier = N;

    fn write_preamble(
        &self,
        _input: &Self::Input,
        notifier: &mut Self::Notifier,
    ) -> anyhow::Result<()> {
        notifier.info("Getting target specifier from config... ")
    }

    fn on_success(
        &self,
        output: &Self::Output,
        notifier: &mut Self::Notifier,
    ) -> anyhow::Result<()> {
        let ffx_diagnostics_formatting::ReadableQuery { kind, value } =
            ffx_diagnostics_formatting::format_query(output);
        if value.is_empty() {
            notifier.on_success(format!("The target specifier is {kind}"))
        } else {
            let colors = crate::colors_for_context(self.0);
            let safe_value = safe_string::TermSafe::from_str_escaped(&value);
            notifier.on_success(format!(
                "The target specifier is {kind} and is \"{}{}{}\"",
                colors.green, safe_value, colors.reset
            ))
        }
    }

    fn check<'a>(
        &'a mut self,
        _input: Self::Input,
        _notifier: &'a mut Self::Notifier,
    ) -> CheckFut<'a, Self::Output> {
        let res = (|| {
            let opt_s = ffx_target::get_target_specifier(self.0)?;
            if self.0.is_strict() && opt_s.as_deref().is_none_or(str::is_empty) {
                return Err(TargetSpecifierError::MissingTargetInStrictMode.into());
            }
            Ok(TargetInfoQuery::try_from(opt_s).map_err(TargetSpecifierError::from)?)
        })();
        Box::pin(std::future::ready(res))
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use ffx_config::environment::ExecutableKind;

    #[fuchsia::test]
    async fn test_target_identifier() {
        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::TARGET_DEFAULT_KEY, "foobar")
            .build()
            .expect("initializing config");
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let (target, _) = GetTargetSpecifier::new(&env.context)
            .check_with_notifier((), &mut notifier)
            .await
            .expect("running checks");
        if let TargetInfoQuery::NodenameOrId(n) = target {
            assert_eq!(n, "foobar");
        } else {
            panic!("Unexpected target: {target:?}")
        };
    }

    #[fuchsia::test]
    async fn test_target_identifier_empty() {
        let env = ffx_config::test_env().build().expect("initializing config");
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let (target, _) = GetTargetSpecifier::new(&env.context)
            .check_with_notifier((), &mut notifier)
            .await
            .expect("running checks");
        assert!(matches!(target, TargetInfoQuery::First));
    }

    #[fuchsia::test]
    async fn test_target_identifier_escapes_control_characters() {
        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::TARGET_DEFAULT_KEY, "target\x1b[31m_evil\t\0")
            .build()
            .expect("initializing config");
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let (target, _) = GetTargetSpecifier::new(&env.context)
            .check_with_notifier((), &mut notifier)
            .await
            .expect("running checks");
        if let TargetInfoQuery::NodenameOrId(n) = target {
            assert_eq!(n, "target\x1b[31m_evil\t\0");
        } else {
            panic!("Unexpected target: {target:?}")
        };

        let output: String = notifier.into();
        assert!(!output.contains('\x1b'));
        assert!(!output.contains('\t'));
        assert!(!output.contains('\0'));
        assert!(output.contains("target\\u{1b}[31m_evil\\t\\u{0}"));
    }

    #[fuchsia::test]
    async fn test_target_identifier_strict_missing_errors() {
        let strict_ctx =
            EnvironmentContext::strict(ExecutableKind::Test, ffx_config::ConfigMap::new()).unwrap();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let err = GetTargetSpecifier::new(&strict_ctx)
            .check_with_notifier((), &mut notifier)
            .await
            .expect_err("expected strict mode without target to fail")
            .to_string();
        assert!(err.contains("--target"), "Got: {err}");
    }

    #[fuchsia::test]
    async fn test_target_identifier_strict_explicit_succeeds_no_ansi() {
        let strict_ctx = EnvironmentContext::strict(
            ExecutableKind::Test,
            [("target".to_owned(), serde_json::json!({ "default": "my-strict-node" }))]
                .into_iter()
                .collect(),
        )
        .unwrap();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let (target, _) = GetTargetSpecifier::new(&strict_ctx)
            .check_with_notifier((), &mut notifier)
            .await
            .expect("explicit target in strict mode should succeed");
        assert!(matches!(target, TargetInfoQuery::NodenameOrId(ref n) if n == "my-strict-node"));
        let output: String = notifier.into();
        assert!(!output.contains('\x1b'), "strict output must not contain ANSI escapes: {output}");
        assert!(output.contains("my-strict-node"), "Got: {output}");
    }
}
