// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! CLI entrypoint for `bv-smt`, a proof-producing `QF_UFBVLIA` BitVector SMT solver.

use anyhow::{Context, Result};
use bv_smt::limb::{LimbRequest, solve_limb};
use bv_smt::parser::parse_smt2;
use bv_smt::slice::{SliceRequest, solve_slice};
use bv_smt::solver::{SolveResult, SolverConfig, solve_problem};
use bv_smt::spatial::{SpatialRequest, plan_spatial};
use clap::{Parser, ValueEnum};
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;

#[derive(Copy, Clone, Eq, PartialEq, ValueEnum, Debug)]
enum ProofFormat {
    Json,
    Sexpr,
}

#[derive(Parser, Debug)]
#[command(name = "bv-smt", about = "Proof-producing QF_UFBVLIA BitVector SMT solver")]
struct Cli {
    /// Input SMT-LIB2 file (or `-` / omitted for stdin).
    file: Option<PathBuf>,

    /// Emit a trimmed proof certificate on `unsat`.
    #[arg(long)]
    proof: bool,

    /// Proof certificate format (`json` or `sexpr`).
    #[arg(long, value_enum, default_value = "json")]
    proof_format: ProofFormat,

    /// Independently self-verify the generated proof certificate before printing.
    #[arg(long)]
    verify_proof: bool,

    /// Print model on `sat`.
    #[arg(long)]
    model: bool,

    /// Optional path to `cadical` binary for localized `bv_bitblast_leaf` fallback.
    #[arg(long)]
    cadical: Option<String>,

    /// Disable localized bit-blasting leaf fallback.
    #[arg(long)]
    no_bitblast: bool,

    /// Maximum CDCL conflicts before returning `unknown`.
    #[arg(long, default_value_t = 20_000)]
    max_conflicts: u64,

    /// Wall-clock timeout in milliseconds before returning `unknown`.
    #[arg(long)]
    timeout_ms: Option<u64>,

    /// Run spatial-carving and interval-offset planner on a JSON request from stdin/file.
    #[arg(long, conflicts_with_all = ["solve_slice", "solve_limb"])]
    plan_spatial: bool,

    /// Run proof-producing byte-slice theory solver on a JSON request from stdin/file.
    #[arg(long, conflicts_with_all = ["plan_spatial", "solve_limb"])]
    solve_slice: bool,

    /// Run multi-limb polynomial quotient and carry-witness solver on a JSON request from stdin/file.
    #[arg(long, conflicts_with_all = ["plan_spatial", "solve_slice"])]
    solve_limb: bool,
}

fn main() -> Result<std::process::ExitCode> {
    let mut raw_args = std::env::args().skip(1).peekable();
    match raw_args.peek().map(String::as_str) {
        Some("bv-extract") => {
            raw_args.next();
            return bv_smt::oracle::dispatch_bv_extract(raw_args.collect());
        }
        Some("bv-discharge") => {
            raw_args.next();
            return bv_smt::oracle::dispatch_bv_discharge(raw_args.collect());
        }
        Some("bv-patch") => {
            raw_args.next();
            return bv_smt::oracle::dispatch_bv_patch(raw_args.collect());
        }
        _ => {}
    }

    let cli = Cli::parse();
    let input = match &cli.file {
        Some(p) if p.as_os_str() != "-" => {
            fs::read_to_string(p).with_context(|| format!("failed to read {}", p.display()))?
        }
        _ => {
            let mut buf = String::new();
            io::stdin().read_to_string(&mut buf)?;
            buf
        }
    };

    if cli.plan_spatial {
        let mut req: SpatialRequest =
            serde_json::from_str(&input).context("failed to parse spatial planner JSON request")?;
        if let Some(t) = cli.timeout_ms {
            req.timeout_ms = t;
        }
        let resp = plan_spatial(&req);
        println!("{}", serde_json::to_string(&resp)?);
        return Ok(std::process::ExitCode::SUCCESS);
    }

    if cli.solve_slice {
        let mut req: SliceRequest =
            serde_json::from_str(&input).context("failed to parse slice solver JSON request")?;
        if let Some(t) = cli.timeout_ms {
            req.timeout_ms = t;
        }
        let resp = solve_slice(&req);
        println!("{}", serde_json::to_string(&resp)?);
        return Ok(std::process::ExitCode::SUCCESS);
    }

    if cli.solve_limb {
        let mut req: LimbRequest =
            serde_json::from_str(&input).context("failed to parse limb solver JSON request")?;
        if let Some(t) = cli.timeout_ms {
            req.timeout_ms = t;
        }
        let resp = solve_limb(&req);
        println!("{}", serde_json::to_string(&resp)?);
        return Ok(std::process::ExitCode::SUCCESS);
    }

    let mut prob = parse_smt2(&input)?;
    let cfg = SolverConfig {
        max_conflicts: cli.max_conflicts,
        timeout_ms: cli.timeout_ms,
        cadical_path: cli.cadical,
        enable_bitblast: !cli.no_bitblast,
        verify_output_proof: cli.verify_proof,
        ..SolverConfig::default()
    };

    match solve_problem(&mut prob, &cfg)? {
        SolveResult::Unsat { cert } => {
            println!("unsat");
            if cli.proof {
                match cli.proof_format {
                    ProofFormat::Json => {
                        println!("{}", serde_json::to_string(&cert)?);
                    }
                    ProofFormat::Sexpr => {
                        print!("{}", cert.fmt_sexpr(&prob.db));
                    }
                }
            }
        }
        SolveResult::Sat { model } => {
            println!("sat");
            if cli.model || prob.want_model {
                println!("(model");
                let sort_map: std::collections::HashMap<&str, String> = prob
                    .consts
                    .iter()
                    .map(|(name, sort, _)| {
                        let s = match sort {
                            bv_smt::ast::Sort::Bool => "Bool".to_string(),
                            bv_smt::ast::Sort::Int => "Int".to_string(),
                            bv_smt::ast::Sort::Bv(w) => format!("(_ BitVec {w})"),
                        };
                        (name.as_str(), s)
                    })
                    .collect();
                let mut entries: Vec<_> = model.iter().collect();
                entries.sort_by_key(|(k, _)| *k);
                for (k, v) in entries {
                    let s = sort_map.get(k.as_str()).map(String::as_str).unwrap_or("_");
                    println!("  (define-fun {k} () {s} {v})");
                }
                println!(")");
            }
        }
        SolveResult::Unknown(reason) => {
            println!("unknown");
            eprintln!("; bv-smt unknown: {reason}");
        }
    }
    Ok(std::process::ExitCode::SUCCESS)
}
