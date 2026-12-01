// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use argh::FromArgs;
use std::path::PathBuf;
use std::process::ExitCode;

mod bind_generator;
mod board_compiler;
mod cml_generator;
mod constants;
mod cpp_generator;
mod driver_compiler;
mod json5_span;
mod lint;
mod parser;
mod property_def;
mod rust_generator;
mod workarounds;

#[derive(FromArgs)]
/// DML Compiler
struct Args {
    #[argh(subcommand)]
    subcommand: Subcommand,
}

#[derive(FromArgs)]
#[argh(subcommand)]
enum Subcommand {
    CompileBoard(CompileBoardArgs),
    CompileDriver(CompileDriverArgs),
    GenerateConstants(GenerateConstantsArgs),
    Lint(LintArgs),
}

#[derive(FromArgs, Clone)]
#[argh(subcommand, name = "compile-board")]
/// Compile board configuration DML.
pub struct CompileBoardArgs {
    #[argh(positional)]
    /// input board DML file
    pub input_file: String,

    #[argh(option)]
    /// output directory for generated board config and manifest/bind files
    pub out_dir: Option<String>,

    #[argh(option)]
    /// path to output board config FIDL file
    pub fidl_output: Option<String>,

    #[argh(option)]
    /// path to output CML file
    pub cml_output: Option<String>,

    #[argh(option)]
    /// path to output bind file
    pub bind_output: Option<String>,

    #[argh(option)]
    /// root directory for '//'-prefixed includes
    pub includeroot: Option<PathBuf>,

    #[argh(option)]
    /// search path for relative includes (may be repeated)
    pub includepath: Vec<PathBuf>,

    #[argh(option)]
    /// path to output Ninja/Make depfile listing included DML files
    pub depfile: Option<PathBuf>,
}

#[derive(FromArgs, Clone)]
#[argh(subcommand, name = "compile-driver")]
/// Compile driver DML (generates bind rules, component manifests, and metadata C++ parser).
pub struct CompileDriverArgs {
    #[argh(positional)]
    /// input driver DML file
    pub input_file: String,

    #[argh(option)]
    /// path to output C++ parser header file
    pub h_output: Option<String>,

    #[argh(option)]
    /// path to output C++ parser source file
    pub cc_output: Option<String>,

    #[argh(option)]
    /// path to output Rust parser source file
    pub rs_output: Option<String>,

    #[argh(option)]
    /// path to output CML file
    pub cml_output: Option<String>,

    #[argh(option)]
    /// path to output bind file
    pub bind_output: Option<String>,

    #[argh(option)]
    /// namespace for the generated C++ parser
    pub namespace: Option<String>,

    #[argh(option)]
    /// root directory for '//'-prefixed includes
    pub includeroot: Option<PathBuf>,

    #[argh(option)]
    /// search path for relative includes (may be repeated)
    pub includepath: Vec<PathBuf>,

    #[argh(option)]
    /// path to output Ninja/Make depfile listing included DML files
    pub depfile: Option<PathBuf>,
}

#[derive(FromArgs, Clone)]
#[argh(subcommand, name = "generate-constants")]
/// Generate C++ header and/or Rust source library from a DML constants file.
pub struct GenerateConstantsArgs {
    #[argh(positional)]
    /// input DML constants file
    pub input_file: String,

    #[argh(option)]
    /// root directory for '//'-prefixed includes
    pub includeroot: Option<PathBuf>,

    #[argh(option)]
    /// search path for relative includes (may be repeated)
    pub includepath: Vec<PathBuf>,

    #[argh(option)]
    /// path to output Ninja/Make depfile listing included DML files
    pub depfile: Option<PathBuf>,

    #[argh(option)]
    /// path to output C++ header file
    pub h_output: Option<String>,

    #[argh(option)]
    /// outer C++ namespace (defaults to "dml"; pass "" for no outer wrapper)
    pub namespace: Option<String>,

    #[argh(option)]
    /// include guard macro name for the generated C++ header (defaults to sanitized --header-path or --h-output)
    pub include_guard: Option<String>,

    #[argh(option)]
    /// logical C++ header include path used to derive a deterministic include guard
    pub header_path: Option<String>,

    #[argh(option)]
    /// path to output Rust source file
    pub rs_output: Option<String>,
}

#[derive(FromArgs, Clone)]
#[argh(subcommand, name = "lint")]
/// Lint DML files for antipatterns and errors.
pub struct LintArgs {
    #[argh(option, default = "\"text\".to_string()")]
    /// output format: "text" (default) or "json"
    pub format: String,

    #[argh(option)]
    /// optional path to write output instead of stdout
    pub output: Option<PathBuf>,

    #[argh(positional)]
    /// input DML files to lint
    pub files: Vec<String>,
}

fn get_current_year() -> String {
    use chrono::Datelike;
    chrono::Utc::now().year().to_string()
}

fn main() -> ExitCode {
    let args: Args = argh::from_env();
    let year = get_current_year();
    match args.subcommand {
        Subcommand::CompileBoard(board_args) => {
            if let Err(err) = board_compiler::compile_board(&board_args, &year) {
                eprintln!("Error: {err:?}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Subcommand::CompileDriver(driver_args) => {
            if let Err(err) = driver_compiler::compile_driver(&driver_args, &year) {
                eprintln!("Error: {err:?}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Subcommand::GenerateConstants(const_args) => {
            if let Err(err) = constants::generate_constants(&const_args, &year) {
                eprintln!("Error: {err:?}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Subcommand::Lint(lint_args) => match lint::run_lint(&lint_args) {
            Ok(has_errors) => {
                if has_errors {
                    ExitCode::from(1)
                } else {
                    ExitCode::SUCCESS
                }
            }
            Err(err) => {
                eprintln!("Error: {err:?}");
                ExitCode::from(2)
            }
        },
    }
}
