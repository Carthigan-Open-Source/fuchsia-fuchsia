// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::compiler::CompilerError;
use crate::errors::UserError;
use crate::parser::common::{BindParserError, CompoundIdentifier};
use crate::parser::{bind_composite, bind_library, bind_rules};
use std::fmt;
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq)]
pub enum LinterError {
    LibraryNameMustNotContainUnderscores(CompoundIdentifier),
    TrivialBindRulesForTest,
}

impl fmt::Display for LinterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", UserError::from(self.clone()))
    }
}

pub fn lint_library<'a>(library: &bind_library::Ast) -> Result<(), LinterError> {
    if library.name.name.contains("_") {
        return Err(LinterError::LibraryNameMustNotContainUnderscores(library.name.clone()));
    }

    Ok(())
}

fn has_nontrivial_statement(statements: &[bind_rules::Statement<'_>]) -> bool {
    statements.iter().any(|stmt| match stmt {
        bind_rules::Statement::ConditionStatement { condition, .. } => {
            matches!(condition.op, bind_rules::ConditionOp::NotEquals)
        }
        bind_rules::Statement::Accept { .. }
        | bind_rules::Statement::True { .. }
        | bind_rules::Statement::False { .. } => false,
        bind_rules::Statement::If { .. } => true,
    })
}

/// Validates that non-composite bind rules are non-trivial enough to warrant a bind test.
pub fn lint_bind_rules_for_test(rules: &bind_rules::Ast<'_>) -> Result<(), LinterError> {
    if has_nontrivial_statement(&rules.statements) {
        Ok(())
    } else {
        Err(LinterError::TrivialBindRulesForTest)
    }
}

/// Validates that composite bind rules are non-trivial enough to warrant a bind test.
///
/// Parent optionality (`optional parent`) is ignored because `bindc test` evaluates each
/// parent's statements independently.
pub fn lint_composite_bind_rules_for_test(
    rules: &bind_composite::Ast<'_>,
) -> Result<(), LinterError> {
    let mut all_parents = std::iter::once(&rules.primary_parent)
        .chain(rules.additional_parents.iter())
        .chain(rules.optional_parents.iter());
    if all_parents.any(|parent| has_nontrivial_statement(&parent.statements)) {
        Ok(())
    } else {
        Err(LinterError::TrivialBindRulesForTest)
    }
}

/// Parses bind rules (non-composite or composite) and validates that they are non-trivial
/// enough to warrant a bind test.
pub fn lint_test_rules(rules_str: &str) -> Result<(), CompilerError> {
    match bind_composite::Ast::try_from(rules_str) {
        Ok(ast) => lint_composite_bind_rules_for_test(&ast).map_err(CompilerError::LinterError),
        Err(BindParserError::CompositeKeyword(_)) => {
            let ast =
                bind_rules::Ast::try_from(rules_str).map_err(CompilerError::BindParserError)?;
            lint_bind_rules_for_test(&ast).map_err(CompilerError::LinterError)
        }
        Err(e) => Err(CompilerError::BindParserError(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::make_identifier;

    #[test]
    fn library_lint_success() {
        let ast = bind_library::Ast {
            name: make_identifier!["valid", "library", "name"],
            using: vec![],
            declarations: vec![],
        };

        assert_eq!(lint_library(&ast), Ok(()));
    }

    #[test]
    fn library_name_has_underscores() {
        let ast = bind_library::Ast {
            name: make_identifier!["invalid", "library_name"],
            using: vec![],
            declarations: vec![],
        };

        assert_eq!(
            lint_library(&ast),
            Err(LinterError::LibraryNameMustNotContainUnderscores(make_identifier![
                "invalid",
                "library_name"
            ]))
        );
    }

    #[test]
    fn empty_rules_rejected() {
        assert!(matches!(
            lint_test_rules(""),
            Err(CompilerError::BindParserError(BindParserError::NoStatements(_)))
        ));
        assert!(matches!(
            lint_test_rules("using fuchsia;"),
            Err(CompilerError::BindParserError(BindParserError::NoStatements(_)))
        ));
    }

    #[test]
    fn trivial_equality_rules_rejected() {
        assert_eq!(
            lint_test_rules("fuchsia.BIND_PROTOCOL == 1; fuchsia.COMPATIBLE == \"foo,bar\";"),
            Err(CompilerError::LinterError(LinterError::TrivialBindRulesForTest))
        );
    }

    #[test]
    fn trivial_single_and_multi_accept_rules_rejected() {
        assert_eq!(
            lint_test_rules("accept fuchsia.COMPATIBLE { \"foo,bar\" }"),
            Err(CompilerError::LinterError(LinterError::TrivialBindRulesForTest))
        );
        assert_eq!(
            lint_test_rules(
                "fuchsia.BIND_PROTOCOL == 1; accept fuchsia.COMPATIBLE { \"foo,a\", \"foo,b\", \"foo,c\" }"
            ),
            Err(CompilerError::LinterError(LinterError::TrivialBindRulesForTest))
        );
    }

    #[test]
    fn trivial_composite_with_optional_parent_rejected() {
        let rules = r#"
            composite foo;
            using fuchsia;
            primary parent "pdev" {
                fuchsia.COMPATIBLE == "foo,bar";
            }
            parent "i2c" {
                accept fuchsia.Service {
                    "fuchsia.hardware.i2c.Service",
                    "fuchsia.hardware.i2c.Service2",
                }
            }
            optional parent "gpio" {
                fuchsia.Service == "fuchsia.hardware.gpio.Service";
            }
        "#;
        assert_eq!(
            lint_test_rules(rules),
            Err(CompilerError::LinterError(LinterError::TrivialBindRulesForTest))
        );
    }

    #[test]
    fn nontrivial_not_equals_accepted() {
        assert_eq!(lint_test_rules("fuchsia.NAME != \"serial-impl\";"), Ok(()));
    }

    #[test]
    fn nontrivial_if_else_accepted() {
        let rules = r#"
            if fuchsia.BIND_PROTOCOL == 1 {
                fuchsia.COMPATIBLE == "a";
            } else {
                fuchsia.COMPATIBLE == "b";
            }
        "#;
        assert_eq!(lint_test_rules(rules), Ok(()));
    }

    #[test]
    fn trivial_true_and_false_rejected() {
        assert_eq!(
            lint_test_rules("true;"),
            Err(CompilerError::LinterError(LinterError::TrivialBindRulesForTest))
        );
        assert_eq!(
            lint_test_rules("false;"),
            Err(CompilerError::LinterError(LinterError::TrivialBindRulesForTest))
        );
        let composite_true_false = r#"
            composite foo;
            primary parent "pdev" {
                true;
            }
            parent "aux" {
                false;
            }
        "#;
        assert_eq!(
            lint_test_rules(composite_true_false),
            Err(CompilerError::LinterError(LinterError::TrivialBindRulesForTest))
        );
    }

    #[test]
    fn nontrivial_composite_mixed_parents_accepted() {
        let primary_nontrivial = r#"
            composite foo;
            primary parent "pdev" {
                if fuchsia.COMPATIBLE == "a" {
                    true;
                } else {
                    fuchsia.COMPATIBLE == "b";
                }
            }
            parent "gpio" {
                fuchsia.Service == "fuchsia.hardware.gpio.Service";
            }
        "#;
        assert_eq!(lint_test_rules(primary_nontrivial), Ok(()));

        let additional_nontrivial = r#"
            composite foo;
            primary parent "pdev" {
                fuchsia.COMPATIBLE == "a";
            }
            parent "power" {
                fuchsia.NAME != "wlan";
            }
        "#;
        assert_eq!(lint_test_rules(additional_nontrivial), Ok(()));

        let optional_nontrivial = r#"
            composite foo;
            primary parent "pdev" {
                fuchsia.COMPATIBLE == "a";
            }
            optional parent "adc" {
                if fuchsia.NAME == "adc-0" {
                    true;
                } else {
                    fuchsia.ID == 0;
                }
            }
        "#;
        assert_eq!(lint_test_rules(optional_nontrivial), Ok(()));
    }
}
