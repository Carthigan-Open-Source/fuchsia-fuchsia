// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Off-critical-path BV oracle extraction, parallel zero-TCB discharge, and source patching.
//!
//! - **Role**: developer proof tooling `[OUTSIDE TCB]`.
//! - **Subcommands**:
//!   - `lean-sig bv-extract <FILE> [--out-dir <DIR>] [--json] [--timeout <S>] [--overlay <DIR>] [--from-diag <PATH>]`
//!   - `lean-sig bv-discharge <FILE> [--out-dir <DIR>] [--workers <N>] [--tactics <csv>] [--vdec] [--dry-run] [--apply] [--timeout <S>] [--overlay <DIR>]`
//!   - `lean-sig bv-patch <FILE> --solutions <SOLUTIONS_JSON> [--dry-run]`

use anyhow::{Context, Result, bail};
use clap::Parser;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use similar::TextDiff;

fn find_lake_root(start: &Path) -> PathBuf {
    let abs = fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    let mut cur = if abs.is_dir() {
        abs.as_path()
    } else {
        abs.parent().unwrap_or(abs.as_path())
    };
    loop {
        if cur.join("lakefile.lean").is_file() || cur.join("lakefile.toml").is_file() {
            return cur.to_path_buf();
        }
        match cur.parent() {
            Some(p) => cur = p,
            None => return abs.parent().map(Path::to_path_buf).unwrap_or(abs),
        }
    }
}

fn find_repo_root_above(start: &Path) -> Option<PathBuf> {
    let abs = fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    let mut cur = if abs.is_dir() {
        abs.as_path()
    } else {
        abs.parent().unwrap_or(abs.as_path())
    };
    let mut outermost_lake: Option<PathBuf> = None;
    loop {
        if cur.join(".git").exists() {
            return Some(cur.to_path_buf());
        }
        if cur.join("lakefile.lean").is_file() || cur.join("lakefile.toml").is_file() {
            outermost_lake = Some(cur.to_path_buf());
        }
        match cur.parent() {
            Some(p) => cur = p,
            None => return outermost_lake,
        }
    }
}

fn env_overlay_dir() -> Option<PathBuf> {
    std::env::var_os("LEAN_IDE_OVERLAY")
        .or_else(|| std::env::var_os("LEAN_SIG_OVERLAY"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn enforce_brain_overlay_guard(ov: &Path) -> Result<()> {
    let s = ov.to_string_lossy();
    if s.contains("/.gemini/jetski/brain/") || s.ends_with("/.gemini/jetski/brain") {
        bail!(
            "refusing `--overlay {}`: `.gemini/jetski/brain/` is excluded from cleanup; use `<worktree>/.lake/overlays/<lane>`",
            ov.display()
        );
    }
    Ok(())
}

fn is_protected_spec_or_theorems_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.contains("/Spec/")
        || s.ends_with("/Spec.lean")
        || s.contains("/Theorems/")
        || s.ends_with("/Theorems.lean")
        || s.ends_with("/Challenge.lean")
        || s.contains("/Arm64/Trusted/")
}

fn line_col_to_byte(src: &str, line1: usize, col1: usize) -> Option<usize> {
    if line1 == 0 || col1 == 0 {
        return None;
    }
    let mut cur_line = 1usize;
    let mut line_start = 0usize;
    for (idx, b) in src.bytes().enumerate() {
        if cur_line == line1 {
            break;
        }
        if b == b'\n' {
            cur_line += 1;
            line_start = idx + 1;
        }
    }
    if cur_line != line1 {
        return None;
    }
    let rest = &src[line_start..];
    let line_end = rest.find('\n').unwrap_or(rest.len());
    let line_str = &rest[..line_end];
    let mut cur_col = 1usize;
    for (rel_byte, _) in line_str.char_indices() {
        if cur_col == col1 {
            return Some(line_start + rel_byte);
        }
        cur_col += 1;
    }
    if cur_col == col1 {
        Some(line_start + line_str.len())
    } else {
        None
    }
}

fn format_unified_diff(name: &str, old: &str, new: &str) -> String {
    TextDiff::from_lines(old, new)
        .unified_diff()
        .header(&format!("a/{name}"), &format!("b/{name}"))
        .to_string()
}

/// Default ordered portfolio of zero-TCB Lean tactics tried by `lean-sig bv-discharge`.
pub const DEFAULT_TACTICS: &[&str] = &[
    "bv_solve",
    "bv_smt",
    "bv_kernel",
    "grind",
    "bv_omega",
    "decide +kernel",
];

/// Default ordered portfolio of zero-TCB Lean tactics tried by `lean-sig bv-discharge --vdec`.
pub const VDEC_DEFAULT_TACTICS: &[&str] = &[
    "vdec_bv_solve_fast",
    "vdec_tv_pure",
    "vdec_bv_solve",
    "bv_solve",
    "bv_smt",
    "bv_omega",
    "omega",
];

/// Default per-tactic check timeout in seconds for standalone obligation discharge.
pub const DEFAULT_PER_TACTIC_TIMEOUT_SECS: u64 = 60;

/// Default worker thread count for `lean-sig bv-discharge`.
pub const DEFAULT_WORKERS: usize = 4;

const LEAN_APACHE_HEADER: &str = "\
/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the \"Apache 2.0\"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an \"AS IS\" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/
";

static ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

static RE_LEANSIG_INFO_BV_ORACLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^L(\d+):(\d+)(?:-L?\d+:\d+)?\s+info:\s+\[bv_oracle\]\s+VALIDATED\s*\((\d+)\s*ms\)\s*(?:\|\s*)?JSON:(.*)$",
    )
    .expect("valid regex")
});

static RE_RAW_LEAN_INFO_BV_ORACLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(.+?):(\d+):(\d+):\s+info:\s+\[bv_oracle\]\s+VALIDATED\s*\((\d+)\s*ms\)\s*(?:\|\s*)?JSON:(.*)$",
    )
    .expect("valid regex")
});

static RE_RAW_LEAN_INFO_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.+?):(\d+):(\d+):\s+info:\s*$").expect("valid regex"));

static RE_BV_ORACLE_BODY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[bv_oracle\]\s+VALIDATED\s*\((\d+)\s*ms\)\s*(?:\|\s*)?JSON:(.*)$")
        .expect("valid regex")
});

/// CLI arguments for `lean-sig bv-extract`.
#[derive(Parser, Debug)]
#[command(
    name = "lean-sig bv-extract",
    about = "Extract validated `[bv_oracle]` obligations into standalone minimal Lean files",
    after_help = "Examples:\n  tools/dev/lean-sig/lean-sig bv-extract Proofs/BitOps.lean\n  tools/dev/lean-sig/lean-sig bv-extract Proofs/BitOps.lean --out-dir .lake/bv_discharge/BitOps --json\n  tools/dev/lean-sig/lean-sig bv-extract Proofs/BitOps.lean --from-diag diag.log"
)]
pub struct BvExtractCli {
    /// Target Lean source file containing `bv_oracle` calls.
    pub file: PathBuf,

    /// Output directory for `obligations.json` and standalone `bv_obl_<id>.lean` files
    /// (defaults to `<lake-root>/.lake/bv_discharge/<stem>`).
    #[arg(long = "out-dir")]
    pub out_dir: Option<PathBuf>,

    /// Emit machine-readable JSON summary to stdout.
    #[arg(long)]
    pub json: bool,

    /// Timeout in seconds forwarded to `lean-sig check`.
    #[arg(long = "timeout")]
    pub timeout: Option<u64>,

    /// Overlay `.olean` directory forwarded to `lean-sig check`.
    #[arg(long = "overlay")]
    pub overlay: Option<PathBuf>,

    /// Read diagnostic output from `<PATH>` (or `-` for stdin) instead of running `lean-sig check`.
    #[arg(long = "from-diag")]
    pub from_diag: Option<PathBuf>,
}

/// CLI arguments for `lean-sig bv-discharge`.
#[derive(Parser, Debug)]
#[command(
    name = "lean-sig bv-discharge",
    about = "Extract `[bv_oracle]` obligations and discharge them in parallel with zero-TCB tactics",
    after_help = "Examples:\n  tools/dev/lean-sig/lean-sig bv-discharge Proofs/BitOps.lean\n  tools/dev/lean-sig/lean-sig bv-discharge Proofs/BitOps.lean --workers 4 --apply\n  tools/dev/lean-sig/lean-sig bv-discharge Proofs/BitOps.lean --vdec --workers 4 --apply\n  tools/dev/lean-sig/lean-sig bv-discharge Proofs/BitOps.lean --tactics bv_solve,bv_smt,bv_omega --dry-run --apply"
)]
pub struct BvDischargeCli {
    /// Target Lean source file containing `bv_oracle` calls.
    pub file: PathBuf,

    /// Output directory for extracted obligations, solutions, and hard obligations
    /// (defaults to `<lake-root>/.lake/bv_discharge/<stem>`).
    #[arg(long = "out-dir")]
    pub out_dir: Option<PathBuf>,

    /// Maximum number of parallel worker threads checking standalone obligation files.
    #[arg(long = "workers", default_value_t = DEFAULT_WORKERS)]
    pub workers: usize,

    /// Comma-separated ordered list of zero-TCB tactics to try
    /// (default: `bv_solve,bv_smt,bv_kernel,grind,bv_omega,decide +kernel`; or with `--vdec`:
    /// `vdec_bv_solve_fast,vdec_tv_pure,vdec_bv_solve,bv_solve,bv_smt,bv_omega,omega`).
    #[arg(long = "tactics")]
    pub tactics: Option<String>,

    /// Use the VDec zero-TCB tactic portfolio (`vdec_bv_solve_fast,vdec_tv_pure,vdec_bv_solve,bv_solve,bv_smt,bv_omega,omega`)
    /// and include `ProofLib.VDec.High.Fuse` / `ProofLib.VDec.Transfer.AutoEquiv` imports and
    /// `open VDec.High VDec.Transfer` in standalone obligation files.
    #[arg(long = "vdec")]
    pub vdec: bool,

    /// Preview patch diff without modifying `<FILE>` (when combined with `--apply`).
    #[arg(long = "dry-run")]
    pub dry_run: bool,

    /// Splice all solved tactics back into `<FILE>` via `bv-patch`.
    #[arg(long = "apply")]
    pub apply: bool,

    /// Per-tactic check timeout in seconds (default: 60).
    #[arg(long = "timeout")]
    pub timeout: Option<u64>,

    /// Overlay `.olean` directory forwarded to `lean-sig check`.
    #[arg(long = "overlay")]
    pub overlay: Option<PathBuf>,

    /// Read extraction diagnostics from `<PATH>` (or `-` for stdin) instead of running `lean-sig check`.
    #[arg(long = "from-diag")]
    pub from_diag: Option<PathBuf>,

    /// Emit machine-readable JSON summary to stdout.
    #[arg(long)]
    pub json: bool,
}

/// CLI arguments for `lean-sig bv-patch`.
#[derive(Parser, Debug)]
#[command(
    name = "lean-sig bv-patch",
    about = "Splice solved zero-TCB tactics back into `bv_oracle` sites in a Lean file",
    after_help = "Examples:\n  tools/dev/lean-sig/lean-sig bv-patch Proofs/BitOps.lean --solutions .lake/bv_discharge/BitOps/solutions.json --dry-run\n  tools/dev/lean-sig/lean-sig bv-patch Proofs/BitOps.lean --solutions .lake/bv_discharge/BitOps/solutions.json"
)]
pub struct BvPatchCli {
    /// Target Lean source file to patch.
    pub file: PathBuf,

    /// Path to `solutions.json` containing solved `(line, col, tactic)` entries.
    #[arg(long = "solutions")]
    pub solutions: PathBuf,

    /// Print unified diff without writing `<FILE>`.
    #[arg(long = "dry-run")]
    pub dry_run: bool,
}

/// Structured BV obligation extracted from a `[bv_oracle] VALIDATED` diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BvObligation {
    /// Stable obligation identifier emitted by `bv_oracle`.
    pub id: String,
    /// Source Lean file path.
    pub file: String,
    /// 1-based line number of the `bv_oracle` invocation.
    pub line: usize,
    /// 1-based character column of the `bv_oracle` invocation.
    pub col: usize,
    /// Oracle validation duration in milliseconds.
    pub ms: u64,
    /// Whether (or how many) subexpressions were abstracted by the oracle encoder.
    pub abstracted: serde_json::Value,
    /// Closed Lean proposition statement for the obligation.
    pub stmt: String,
    /// Extracted local hypotheses (preserved verbatim from the oracle JSON).
    #[serde(default)]
    pub hyps: Vec<serde_json::Value>,
    /// Optional enclosing declaration name emitted by the oracle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decl: Option<String>,
    /// Path to the emitted standalone minimal Lean file (`bv_obl_<id>.lean`).
    pub standalone_file: String,
}

/// Discharged zero-TCB proof for a single `bv_oracle` site.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BvSolution {
    /// Optional obligation identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Optional source file path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// 1-based line number of the `bv_oracle` token in `<FILE>`.
    pub line: usize,
    /// 1-based character column of the `bv_oracle` token in `<FILE>`.
    pub col: usize,
    /// Replacement zero-TCB tactic text (e.g. `"bv_solve"`, `"bv_smt"`, `"decide +kernel"`).
    pub tactic: String,
    /// Discharge elapsed time in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// Optional multi-line helper declaration (e.g. `private theorem ...`) inserted above
    /// the enclosing top-level declaration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_decl: Option<String>,
}

/// Machine-readable summary emitted by `lean-sig bv-extract --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BvExtractSummary {
    pub file: String,
    pub out_dir: String,
    pub obligations_json: String,
    pub count: usize,
    pub obligations: Vec<BvObligation>,
}

/// Machine-readable summary emitted by `lean-sig bv-discharge --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BvDischargeSummary {
    pub file: String,
    pub out_dir: String,
    pub total: usize,
    pub solved: usize,
    pub unsolved: usize,
    pub applied: bool,
    pub solutions_json: String,
    pub hard_obligations_json: String,
    pub solutions: Vec<BvSolution>,
    pub hard_obligations: Vec<BvObligation>,
}

/// Result of applying [`apply_bv_solutions`] to a Lean source string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BvPatchResult {
    pub new_text: String,
    pub patched_count: usize,
    pub helper_decls_inserted: usize,
}

#[derive(Debug, Clone, Deserialize)]
struct RawBvOracleJson {
    id: String,
    #[serde(default)]
    ms: Option<u64>,
    #[serde(default)]
    abstracted: Option<serde_json::Value>,
    stmt: String,
    #[serde(default)]
    hyps: Vec<serde_json::Value>,
    #[serde(default)]
    decl: Option<String>,
}

/// Sanitize an obligation ID or filename stem into a safe ASCII identifier component.
pub fn sanitize_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "unnamed".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Compute the default scratch output directory `<lake-root>/.lake/bv_discharge/<stem>` for `file`.
pub fn default_bv_out_dir(file: &Path) -> PathBuf {
    let abs = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let lake_root = find_lake_root(&abs);
    let stem = file
        .file_stem()
        .and_then(|s| s.to_str())
        .map(sanitize_id)
        .unwrap_or_else(|| "file".to_string());
    lake_root.join(".lake").join("bv_discharge").join(stem)
}

fn parse_raw_json_prefix(tail: &str) -> Result<RawBvOracleJson> {
    let trimmed = tail.trim_start();
    if !trimmed.starts_with('{') {
        bail!("expected JSON object after `JSON:`, found `{trimmed}`");
    }
    let mut stream = serde_json::Deserializer::from_str(trimmed).into_iter::<RawBvOracleJson>();
    match stream.next() {
        Some(Ok(v)) => Ok(v),
        Some(Err(e)) => bail!("failed to parse `[bv_oracle]` JSON payload: {e}"),
        None => bail!("empty `[bv_oracle]` JSON payload"),
    }
}

/// Parse all `[bv_oracle] VALIDATED (<ms>ms) JSON:<obj>` diagnostics from `output`.
///
/// Accepts both:
/// - Raw Lean CLI format: `<file>:<line1>:<col0>: info: [bv_oracle] VALIDATED (<ms>ms) JSON:<obj>`
///   (normalizing 0-based `col0` to 1-based `col = col0 + 1`, matching `fix-simp-args`), including
///   two-line diagnostics where the `[bv_oracle]` body appears on the following line.
/// - `lean-sig check` format: `L<line1>:<col1> info: [bv_oracle] VALIDATED (<ms>ms) JSON:<obj>`
///   (where `col1` is already 1-based and `default_file` supplies `file`).
pub fn parse_bv_oracle_diagnostics(
    output: &str,
    default_file: &str,
    out_dir: &Path,
) -> Result<Vec<BvObligation>> {
    let mut obligations: Vec<BvObligation> = Vec::new();
    let mut seen: BTreeSet<(String, usize, usize, String)> = BTreeSet::new();
    let mut used_ids: BTreeMap<String, String> = BTreeMap::new();

    let lines: Vec<&str> = output.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        let parsed_hit: Option<(String, usize, usize, u64, &str)> =
            if let Some(caps) = RE_LEANSIG_INFO_BV_ORACLE.captures(trimmed) {
                let line1: usize = caps[1].parse().unwrap_or(0);
                let col1: usize = caps[2].parse().unwrap_or(0);
                let header_ms: u64 = caps[3].parse().unwrap_or(0);
                let json_tail = caps.get(4).map_or("", |m| m.as_str());
                Some((default_file.to_string(), line1, col1, header_ms, json_tail))
            } else if let Some(caps) = RE_RAW_LEAN_INFO_BV_ORACLE.captures(trimmed) {
                let file = caps[1].trim().to_string();
                let line1: usize = caps[2].parse().unwrap_or(0);
                // Raw `lean` CLI columns are 0-based; normalize to 1-based char column.
                let col0: usize = caps[3].parse().unwrap_or(0);
                let col1 = col0 + 1;
                let header_ms: u64 = caps[4].parse().unwrap_or(0);
                let json_tail = caps.get(5).map_or("", |m| m.as_str());
                Some((file, line1, col1, header_ms, json_tail))
            } else if let Some(h_caps) = RE_RAW_LEAN_INFO_HEADER.captures(trimmed) {
                if let Some(next_line) = lines.get(i + 1)
                    && let Some(b_caps) = RE_BV_ORACLE_BODY.captures(next_line.trim())
                {
                    let file = h_caps[1].trim().to_string();
                    let line1: usize = h_caps[2].parse().unwrap_or(0);
                    let col0: usize = h_caps[3].parse().unwrap_or(0);
                    let col1 = col0 + 1;
                    let header_ms: u64 = b_caps[1].parse().unwrap_or(0);
                    let json_tail = b_caps.get(2).map_or("", |m| m.as_str());
                    i += 1;
                    Some((file, line1, col1, header_ms, json_tail))
                } else {
                    None
                }
            } else {
                None
            };

        if let Some((file, line1, col1, header_ms, json_tail)) = parsed_hit {
            if line1 == 0 || col1 == 0 {
                i += 1;
                continue;
            }
            let raw = parse_raw_json_prefix(json_tail).with_context(|| {
                format!("malformed `[bv_oracle]` diagnostic at {file}:{line1}:{col1}")
            })?;
            if !seen.insert((file.clone(), line1, col1, raw.id.clone())) {
                i += 1;
                continue;
            }
            let safe_id = sanitize_id(&raw.id);
            let file_stem = match used_ids.get(&safe_id) {
                Some(prev_stmt) if prev_stmt != &raw.stmt => {
                    format!("bv_obl_{safe_id}_L{line1}_C{col1}")
                }
                _ => {
                    used_ids.entry(safe_id.clone()).or_insert_with(|| raw.stmt.clone());
                    format!("bv_obl_{safe_id}")
                }
            };
            let standalone_path = out_dir.join(format!("{file_stem}.lean"));
            obligations.push(BvObligation {
                id: raw.id,
                file,
                line: line1,
                col: col1,
                ms: raw.ms.unwrap_or(header_ms),
                abstracted: raw.abstracted.unwrap_or(serde_json::Value::Bool(false)),
                stmt: raw.stmt,
                hyps: raw.hyps,
                decl: raw.decl,
                standalone_file: standalone_path.display().to_string(),
            });
        }
        i += 1;
    }

    obligations.sort_by(|a, b| {
        a.line
            .cmp(&b.line)
            .then_with(|| a.col.cmp(&b.col))
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(obligations)
}

fn tactic_requires_vdec(tactic: &str) -> bool {
    tactic.contains("vdec_")
}

/// Render a standalone minimal Lean 4 file for a single extracted BV obligation using `tactic`.
pub fn render_standalone_obligation(obl: &BvObligation, tactic: &str) -> String {
    render_standalone_obligation_with_vdec(obl, tactic, false)
}

/// Render a standalone minimal Lean 4 file for a single extracted BV obligation using `tactic`,
/// optionally including VDec imports (`ProofLib.VDec.High.Fuse`, `ProofLib.VDec.Transfer.AutoEquiv`)
/// and `open VDec.High VDec.Transfer` when `vdec` is enabled or `tactic` invokes a `vdec_*` tactic.
pub fn render_standalone_obligation_with_vdec(
    obl: &BvObligation,
    tactic: &str,
    vdec: bool,
) -> String {
    let thm_name = format!("bv_obl_{}", sanitize_id(&obl.id));
    let stmt = obl.stmt.trim();
    let tac = tactic.trim();
    let use_vdec = vdec || tactic_requires_vdec(tac);

    let mut imports: Vec<&str> = vec!["ProofLib.BV.Solve", "ProofLib.BV.KernelSat"];
    if use_vdec {
        for extra in [
            "ProofLib.VDec.High.Fuse",
            "ProofLib.VDec.Transfer.AutoEquiv",
        ] {
            if !imports.contains(&extra) {
                imports.push(extra);
            }
        }
    }

    let mut out = String::new();
    out.push_str(LEAN_APACHE_HEADER);
    out.push('\n');
    out.push_str("module\n\n");
    for imp in &imports {
        out.push_str(&format!("import {imp}\n"));
    }
    out.push('\n');
    out.push_str("set_option autoImplicit false\n");
    out.push_str("set_option maxHeartbeats 400000\n");
    if use_vdec {
        out.push_str("\nopen Arm64 Carbon VDec.High VDec.Transfer\n");
    }
    out.push('\n');

    if !stmt.contains('\n') && !tac.contains('\n') {
        out.push_str(&format!("theorem {thm_name} : {stmt} := by {tac}\n"));
    } else {
        out.push_str(&format!("theorem {thm_name} :\n"));
        for line in stmt.lines() {
            if line.trim().is_empty() {
                out.push('\n');
            } else {
                out.push_str("    ");
                out.push_str(line);
                out.push('\n');
            }
        }
        out.push_str("    := by\n");
        for line in tac.lines() {
            if line.trim().is_empty() {
                out.push('\n');
            } else {
                out.push_str("  ");
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

/// Atomically write `contents` to `path` via a sibling temporary file + `rename`.
pub fn write_file_atomic(path: &Path, contents: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create parent directory `{}`", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let seq = ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.bv_tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp_path, contents)
        .with_context(|| format!("failed to write temporary file `{}`", tmp_path.display()))?;
    if let Ok(meta) = fs::metadata(path) {
        let _ = fs::set_permissions(&tmp_path, meta.permissions());
    }
    fs::rename(&tmp_path, path).with_context(|| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "failed to atomically rename `{}` to `{}`",
            tmp_path.display(),
            path.display()
        )
    })?;
    Ok(())
}

/// Write `<out-dir>/obligations.json` and every standalone `bv_obl_<id>.lean` file.
pub fn write_extracted_obligations(
    out_dir: &Path,
    obligations: &[BvObligation],
) -> Result<PathBuf> {
    fs::create_dir_all(out_dir)
        .with_context(|| format!("failed to create output directory `{}`", out_dir.display()))?;
    let mut written_standalone: BTreeSet<&str> = BTreeSet::new();
    for obl in obligations {
        if written_standalone.insert(obl.standalone_file.as_str()) {
            let content = render_standalone_obligation(obl, "sorry");
            write_file_atomic(Path::new(&obl.standalone_file), &content)?;
        }
    }
    let obligations_json_path = out_dir.join("obligations.json");
    let json = serde_json::to_string_pretty(obligations)
        .context("failed to serialize obligations.json")?;
    write_file_atomic(&obligations_json_path, &format!("{json}\n"))?;
    Ok(obligations_json_path)
}

/// Parse `solutions.json` supporting either a JSON array `[ {...}, ... ]` or an object map
/// `{ "<id>": { ... }, ... }`.
pub fn parse_solutions_json(json_str: &str) -> Result<Vec<BvSolution>> {
    let val: serde_json::Value =
        serde_json::from_str(json_str).context("failed to parse solutions JSON")?;
    match val {
        serde_json::Value::Array(_) => {
            serde_json::from_value::<Vec<BvSolution>>(val).context("invalid solutions JSON array")
        }
        serde_json::Value::Object(map) => {
            let mut out = Vec::with_capacity(map.len());
            for (k, v) in map {
                let mut sol: BvSolution = serde_json::from_value(v)
                    .with_context(|| format!("invalid solution entry for key `{k}`"))?;
                if sol.id.is_none() {
                    sol.id = Some(k);
                }
                out.push(sol);
            }
            out.sort_by(|a, b| a.line.cmp(&b.line).then_with(|| a.col.cmp(&b.col)));
            Ok(out)
        }
        _ => bail!("solutions JSON must be an array or an object map of solution records"),
    }
}

fn is_lean_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '\''
}

fn line_indent_at(source: &str, byte_offset: usize) -> usize {
    let prefix = &source[..byte_offset.min(source.len())];
    let line_start = prefix.rfind('\n').map_or(0, |p| p + 1);
    source[line_start..byte_offset].chars().count()
}

fn format_replacement_tactic(tactic: &str, col_indent: usize) -> String {
    let trimmed = tactic.trim();
    if !trimmed.contains('\n') {
        return trimmed.to_string();
    }
    let pad = " ".repeat(col_indent);
    let mut lines = trimmed.lines();
    let mut out = String::new();
    if let Some(first) = lines.next() {
        out.push_str(first);
    }
    for line in lines {
        out.push('\n');
        if !line.trim().is_empty() {
            out.push_str(&pad);
            out.push_str(line);
        }
    }
    out
}

fn is_top_level_decl_line(line: &str) -> bool {
    // Must begin at column 0 (no leading indentation).
    if line.starts_with([' ', '\t']) {
        return false;
    }
    const DECL_PREFIXES: &[&str] = &[
        "theorem ",
        "lemma ",
        "def ",
        "abbrev ",
        "example ",
        "instance ",
        "private ",
        "public ",
        "protected ",
        "noncomputable ",
        "partial ",
        "unsafe ",
    ];
    DECL_PREFIXES.iter().any(|p| line.starts_with(p))
}

/// Find the byte offset of the enclosing top-level declaration above `byte_offset` so a
/// `private theorem` helper can be inserted directly before it (above attached `@[...]` / `/--`).
fn find_enclosing_decl_start(source: &str, byte_offset: usize) -> usize {
    let mut line_starts: Vec<usize> = Vec::new();
    line_starts.push(0);
    for (idx, b) in source.bytes().enumerate() {
        if b == b'\n' && idx + 1 <= source.len() {
            line_starts.push(idx + 1);
        }
    }
    let cur_line_idx = match line_starts.binary_search(&byte_offset) {
        Ok(i) => i,
        Err(i) => i.saturating_sub(1),
    };
    let line_text = |idx: usize| -> &str {
        let s = line_starts[idx];
        let e = line_starts.get(idx + 1).copied().unwrap_or(source.len());
        source[s..e].trim_end_matches(['\r', '\n'])
    };

    for idx in (0..=cur_line_idx).rev() {
        if is_top_level_decl_line(line_text(idx)) {
            // Walk up past contiguous attached `@[...]` attributes or `/-- ... -/` doc comments.
            let mut anchor = idx;
            let mut in_doc_block = false;
            while anchor > 0 {
                let prev = line_text(anchor - 1);
                let trimmed = prev.trim();
                if in_doc_block {
                    anchor -= 1;
                    if trimmed.starts_with("/--") || trimmed.starts_with("/-") {
                        in_doc_block = false;
                    }
                } else if trimmed.starts_with("@[") && !prev.starts_with([' ', '\t']) {
                    anchor -= 1;
                } else if trimmed.ends_with("-/") && !prev.starts_with([' ', '\t']) {
                    anchor -= 1;
                    if !trimmed.starts_with("/--") && !trimmed.starts_with("/-") {
                        in_doc_block = true;
                    }
                } else {
                    break;
                }
            }
            return line_starts[anchor];
        }
    }

    // Fallback: insert after leading header (`module`, `import`, `open`, `set_option`, comments).
    let mut after_header = 0usize;
    for idx in 0..line_starts.len() {
        let t = line_text(idx).trim();
        if t.is_empty()
            || t == "module"
            || t.starts_with("import ")
            || t.starts_with("public import ")
            || t.starts_with("open ")
            || t.starts_with("set_option ")
            || t.starts_with("--")
        {
            after_header = line_starts.get(idx + 1).copied().unwrap_or(source.len());
        } else {
            break;
        }
    }
    after_header
}

#[derive(Debug, Clone)]
struct ByteEdit {
    start: usize,
    end: usize,
    replacement: String,
}

/// Apply `solutions` to `source` in reverse byte-offset order with strict `bv_oracle` verification.
///
/// Refuses to patch (returning `Err`) if any solution's `(line, col)` no longer literally points
/// to a whole-word `bv_oracle` token, or if two solutions target overlapping spans.
pub fn apply_bv_solutions(source: &str, solutions: &[BvSolution]) -> Result<BvPatchResult> {
    if solutions.is_empty() {
        return Ok(BvPatchResult {
            new_text: source.to_string(),
            patched_count: 0,
            helper_decls_inserted: 0,
        });
    }

    const TOKEN: &str = "bv_oracle";
    let mut edits: Vec<ByteEdit> = Vec::with_capacity(solutions.len());
    let mut token_spans: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut helper_inserts: BTreeMap<usize, Vec<String>> = BTreeMap::new();

    for sol in solutions {
        let tactic = sol.tactic.trim();
        if tactic.is_empty() {
            bail!(
                "refusing to patch L{}:{}: solution tactic is empty",
                sol.line,
                sol.col
            );
        }
        let Some(byte_start) = line_col_to_byte(source, sol.line, sol.col) else {
            bail!(
                "drift detected: L{}:{} is out of bounds for the source file (refusing to patch)",
                sol.line,
                sol.col
            );
        };
        let rest = &source[byte_start..];
        if !rest.starts_with(TOKEN) {
            let preview: String = rest.chars().take(24).collect();
            let preview_escaped = preview.replace('\n', "\\n");
            bail!(
                "drift detected at L{}:{}: expected `{TOKEN}`, found `{preview_escaped}` (refusing to patch)",
                sol.line,
                sol.col
            );
        }
        let byte_end = byte_start + TOKEN.len();
        let prev_is_ident = source[..byte_start]
            .chars()
            .next_back()
            .is_some_and(is_lean_ident_char);
        let next_is_ident = source[byte_end..]
            .chars()
            .next()
            .is_some_and(is_lean_ident_char);
        if prev_is_ident || next_is_ident {
            bail!(
                "drift detected at L{}:{}: `{TOKEN}` is part of a larger identifier (refusing to patch)",
                sol.line,
                sol.col
            );
        }
        if !token_spans.insert((byte_start, byte_end)) {
            bail!(
                "duplicate solution targeting L{}:{} (refusing to patch)",
                sol.line,
                sol.col
            );
        }

        let col_indent = line_indent_at(source, byte_start);
        edits.push(ByteEdit {
            start: byte_start,
            end: byte_end,
            replacement: format_replacement_tactic(tactic, col_indent),
        });

        if let Some(ref helper) = sol.helper_decl {
            let trimmed_helper = helper.trim();
            if !trimmed_helper.is_empty() {
                let ins_byte = find_enclosing_decl_start(source, byte_start);
                let bucket = helper_inserts.entry(ins_byte).or_default();
                if !bucket.iter().any(|existing| existing == trimmed_helper) {
                    bucket.push(trimmed_helper.to_string());
                }
            }
        }
    }

    let mut helper_decls_inserted = 0usize;
    for (ins_byte, decls) in helper_inserts {
        helper_decls_inserted += decls.len();
        let block = format!("{}\n\n", decls.join("\n\n"));
        edits.push(ByteEdit {
            start: ins_byte,
            end: ins_byte,
            replacement: block,
        });
    }

    // Sort in reverse byte-offset order so earlier spans remain valid as we mutate `new_text`.
    // For identical `start`, non-empty replacements sort after zero-length insertions at the same
    // start (unlikely since insertions land at declaration starts, not inside tokens).
    edits.sort_by(|a, b| b.start.cmp(&a.start).then_with(|| b.end.cmp(&a.end)));

    // Verify no overlapping spans.
    for pair in edits.windows(2) {
        let later = &pair[0];
        let earlier = &pair[1];
        if earlier.end > later.start {
            bail!(
                "overlapping patch spans [{}, {}) and [{}, {}) (refusing to patch)",
                earlier.start,
                earlier.end,
                later.start,
                later.end
            );
        }
    }

    let mut new_text = source.to_string();
    for edit in &edits {
        new_text.replace_range(edit.start..edit.end, &edit.replacement);
    }

    Ok(BvPatchResult {
        new_text,
        patched_count: token_spans.len(),
        helper_decls_inserted,
    })
}

fn resolve_check_binary() -> Result<PathBuf> {
    for var in ["LEAN_IDE_BV_CHECK_BIN", "LEAN_SIG_BV_CHECK_BIN"] {
        if let Ok(explicit) = std::env::var(var) {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                return Ok(PathBuf::from(trimmed));
            }
        }
    }
    // Prefer `lean-ide` (Layer 2 single binary); fall back to legacy `lean-sig` if not yet built.
    if let Ok(cwd) = std::env::current_dir() {
        let root = find_repo_root_above(&cwd).unwrap_or_else(|| find_lake_root(&cwd));
        for rel in [
            "tools/dev/target/release/lean-ide",
            "tools/dev/target/debug/lean-ide",
            "arm64-semantics/tools/dev/target/release/lean-ide",
            "tools/dev/target/release/lean-sig",
        ] {
            let cand = root.join(rel);
            if cand.is_file() {
                return Ok(cand);
            }
        }
    }
    Ok(PathBuf::from("lean-ide"))
}

fn is_lean_ide_bin(bin: &Path) -> bool {
    bin.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.starts_with("lean-ide"))
}

struct CheckCapture {
    combined: String,
    exit_code: i32,
}

fn run_check_for_extract(
    file: &Path,
    timeout: Option<u64>,
    overlay: Option<&Path>,
) -> Result<CheckCapture> {
    let bin = resolve_check_binary()?;
    let mut cmd = Command::new(&bin);
    if is_lean_ide_bin(&bin) {
        cmd.arg("check");
        if let Some(t) = timeout {
            cmd.arg("--timeout").arg(t.to_string());
        }
        if let Some(ov) = overlay {
            cmd.arg("--overlay").arg(ov);
        }
        cmd.arg(file);
    } else {
        cmd.arg("check")
            .arg("--allow-sorry")
            .arg("--allow-warnings")
            .arg("--full-diag");
        if let Some(t) = timeout {
            cmd.arg("--timeout").arg(t.to_string());
        }
        if let Some(ov) = overlay {
            cmd.arg("--overlay").arg(ov);
        }
        cmd.arg(file);
    }
    let out = cmd
        .output()
        .with_context(|| format!("failed to execute `{}`", bin.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let combined = if stderr.is_empty() {
        stdout.into_owned()
    } else if stdout.is_empty() {
        stderr.into_owned()
    } else {
        format!("{stdout}\n{stderr}")
    };
    Ok(CheckCapture {
        combined,
        exit_code: out.status.code().unwrap_or(1),
    })
}

/// Candidate relative paths (in priority order) for the `bv-smt` binary under a repository root.
const BV_SMT_REL_CANDIDATES: &[&str] =
    &[".lake/build/bin/bv-smt", "tools/target/release/bv-smt"];

fn absolutize_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    if let Ok(cwd) = std::env::current_dir() {
        let joined = cwd.join(path);
        return fs::canonicalize(&joined).unwrap_or(joined);
    }
    path.to_path_buf()
}

fn find_enclosing_lake_root_local(start_path: &Path) -> Option<PathBuf> {
    let abs = absolutize_path(start_path);
    let mut cur = if abs.is_dir() {
        abs.as_path()
    } else {
        abs.parent().unwrap_or(abs.as_path())
    };
    loop {
        if cur.join("lakefile.lean").is_file() || cur.join("lakefile.toml").is_file() {
            return Some(cur.to_path_buf());
        }
        cur = cur.parent()?;
    }
}

fn push_unique_root(roots: &mut Vec<PathBuf>, dir: PathBuf) {
    if !roots.contains(&dir) {
        roots.push(dir);
    }
}

fn collect_candidate_repo_roots(search_paths: &[&Path]) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for path in search_paths {
        let abs = absolutize_path(path);
        if let Some(lake_root) = find_enclosing_lake_root_local(&abs) {
            if let Some(repo_root) = find_repo_root_above(&lake_root) {
                let canon = fs::canonicalize(&repo_root).unwrap_or(repo_root);
                push_unique_root(&mut roots, canon);
            }
            push_unique_root(&mut roots, lake_root);
        } else {
            let start_dir = if abs.is_dir() {
                abs.as_path()
            } else {
                abs.parent().unwrap_or(abs.as_path())
            };
            for anc in start_dir.ancestors() {
                if anc.join(".lake").is_dir() || anc.join("tools").join("dev").is_dir() {
                    push_unique_root(&mut roots, anc.to_path_buf());
                }
            }
        }
    }
    roots
}

/// Resolve the `bv-smt` binary under `repo_root`, checking
/// `<repo_root>/.lake/build/bin/bv-smt` first and falling back to
/// `<repo_root>/tools/target/release/bv-smt`.
pub fn resolve_bv_smt_in_repo_root(repo_root: &Path) -> Option<PathBuf> {
    for rel in BV_SMT_REL_CANDIDATES {
        let candidate = repo_root.join(rel);
        if candidate.is_file() {
            return Some(fs::canonicalize(&candidate).unwrap_or(candidate));
        }
    }
    None
}

/// Resolve a `LEAN_BV_SMT` value for a standalone check from `search_paths`.
///
/// Returns `None` when `existing_env` already specifies a non-empty `LEAN_BV_SMT` path so the
/// spawned `lean-sig check` process inherits the caller's value unchanged. Otherwise inspects
/// candidate repository roots derived from `search_paths` (lifting split sub-packages to the
/// enclosing repository root) for `.lake/build/bin/bv-smt`, falling back to
/// `tools/target/release/bv-smt`.
pub fn resolve_bv_smt_env_for_paths(
    existing_env: Option<&str>,
    search_paths: &[&Path],
) -> Option<PathBuf> {
    if existing_env.is_some_and(|v| !v.trim().is_empty()) {
        return None;
    }
    for root in collect_candidate_repo_roots(search_paths) {
        if let Some(found) = resolve_bv_smt_in_repo_root(&root) {
            return Some(found);
        }
    }
    None
}

fn resolve_bv_smt_for_standalone(
    standalone_file: &Path,
    source_file: Option<&Path>,
    check_bin: &Path,
) -> Option<PathBuf> {
    let existing = std::env::var("LEAN_BV_SMT").ok();
    let cwd = std::env::current_dir().ok();
    let env_root = std::env::var("LEAN_SIG_ROOT")
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| !p.as_os_str().is_empty() && p.is_dir());
    let mut hints: Vec<&Path> = vec![standalone_file];
    if let Some(src) = source_file {
        hints.push(src);
    }
    if let Some(ref root) = env_root {
        hints.push(root.as_path());
    }
    if let Some(ref dir) = cwd {
        hints.push(dir.as_path());
    }
    hints.push(check_bin);
    resolve_bv_smt_env_for_paths(existing.as_deref(), &hints)
}

fn build_standalone_check_command(
    bin: &Path,
    standalone_file: &Path,
    timeout_secs: u64,
    overlay: Option<&Path>,
    bv_smt_bin: Option<&Path>,
) -> Command {
    let mut cmd = Command::new(bin);
    if is_lean_ide_bin(bin) {
        cmd.arg("check")
            .arg("--json")
            .arg("--timeout")
            .arg(timeout_secs.to_string());
    } else {
        cmd.arg("check")
            .arg("--no-lsp")
            .arg("--no-build-stale-deps")
            .arg("--fail-on-sorry")
            .arg("--force-streak")
            .arg("--timeout")
            .arg(timeout_secs.to_string());
    }
    if let Some(ov) = overlay {
        cmd.arg("--overlay").arg(ov);
    }
    if let Some(smt_bin) = bv_smt_bin {
        cmd.env("LEAN_BV_SMT", smt_bin);
    }
    cmd.arg(standalone_file);
    cmd
}

fn run_check_for_standalone(
    standalone_file: &Path,
    timeout_secs: u64,
    overlay: Option<&Path>,
    source_file: Option<&Path>,
) -> Result<bool> {
    let bin = resolve_check_binary()?;
    let bv_smt_bin = resolve_bv_smt_for_standalone(standalone_file, source_file, &bin);
    let mut cmd = build_standalone_check_command(
        &bin,
        standalone_file,
        timeout_secs,
        overlay,
        bv_smt_bin.as_deref(),
    );
    let out = cmd
        .output()
        .with_context(|| format!("failed to execute `{}`", bin.display()))?;
    if !out.status.success() {
        return Ok(false);
    }
    if is_lean_ide_bin(&bin)
        && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
    {
        let ok = val.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        let errs = val.get("errors").and_then(|v| v.as_u64()).unwrap_or(1);
        let sorries = val.get("sorries").and_then(|v| v.as_u64()).unwrap_or(1);
        return Ok(ok && errs == 0 && sorries == 0);
    }
    Ok(true)
}

fn read_diag_source(from_diag: &Path) -> Result<String> {
    if from_diag == Path::new("-") {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("failed to read diagnostics from stdin")?;
        Ok(buf)
    } else {
        fs::read_to_string(from_diag)
            .with_context(|| format!("failed to read diagnostic file `{}`", from_diag.display()))
    }
}

/// Core extraction step shared by `bv-extract` and `bv-discharge`.
pub fn execute_bv_extract(
    file: &Path,
    out_dir: Option<&Path>,
    timeout: Option<u64>,
    overlay: Option<&Path>,
    from_diag: Option<&Path>,
) -> Result<BvExtractSummary> {
    if from_diag.is_none() && !file.exists() {
        bail!("lean-sig bv-extract: no such file: {}", file.display());
    }
    let resolved_out_dir = out_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_bv_out_dir(file));

    let diag_text = if let Some(diag_path) = from_diag {
        read_diag_source(diag_path)?
    } else {
        let cap = run_check_for_extract(file, timeout, overlay)?;
        let preview =
            parse_bv_oracle_diagnostics(&cap.combined, &file.display().to_string(), &resolved_out_dir)?;
        if preview.is_empty() && cap.exit_code != 0 {
            bail!(
                "lean-sig bv-extract: `lean-sig check` failed (exit {}) with no `[bv_oracle]` diagnostics:\n{}",
                cap.exit_code,
                cap.combined
            );
        }
        cap.combined
    };

    let obligations =
        parse_bv_oracle_diagnostics(&diag_text, &file.display().to_string(), &resolved_out_dir)?;
    let obligations_json_path = write_extracted_obligations(&resolved_out_dir, &obligations)?;

    Ok(BvExtractSummary {
        file: file.display().to_string(),
        out_dir: resolved_out_dir.display().to_string(),
        obligations_json: obligations_json_path.display().to_string(),
        count: obligations.len(),
        obligations,
    })
}

/// Dispatch `lean-sig bv-extract`.
pub fn dispatch_bv_extract(raw_args: Vec<String>) -> Result<ExitCode> {
    let cli = BvExtractCli::parse_from(
        std::iter::once("lean-sig bv-extract".to_string()).chain(raw_args),
    );
    if let Some(ov) = cli.overlay.clone().or_else(env_overlay_dir) {
        enforce_brain_overlay_guard(&ov)?;
    }
    let summary = execute_bv_extract(
        &cli.file,
        cli.out_dir.as_deref(),
        cli.timeout,
        cli.overlay.as_deref(),
        cli.from_diag.as_deref(),
    )?;
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!(
            "Extracted {} BV obligation(s) from `{}` into `{}` (`{}`).",
            summary.count, summary.file, summary.out_dir, summary.obligations_json
        );
        for obl in &summary.obligations {
            println!(
                "  - {} at L{}:{} ({}ms) -> {}",
                obl.id, obl.line, obl.col, obl.ms, obl.standalone_file
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Parse a comma-separated tactic list (or fall back to [`DEFAULT_TACTICS`]).
pub fn parse_tactic_portfolio(raw: Option<&str>) -> Result<Vec<String>> {
    parse_tactic_portfolio_with_vdec(raw, false)
}

/// Parse a comma-separated tactic list, falling back to [`VDEC_DEFAULT_TACTICS`] when `vdec` is
/// enabled or [`DEFAULT_TACTICS`] otherwise. Explicit `--tactics` always overrides `--vdec`.
pub fn parse_tactic_portfolio_with_vdec(raw: Option<&str>, vdec: bool) -> Result<Vec<String>> {
    match raw {
        None => {
            let defaults = if vdec {
                VDEC_DEFAULT_TACTICS
            } else {
                DEFAULT_TACTICS
            };
            Ok(defaults.iter().map(|s| (*s).to_string()).collect())
        }
        Some(csv) => {
            let tactics: Vec<String> = csv
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if tactics.is_empty() {
                bail!("`--tactics` must specify at least one non-empty tactic");
            }
            Ok(tactics)
        }
    }
}

/// Discharge extracted obligations in parallel using a caller-provided checker closure.
///
/// Deduplicates work by `standalone_file` so multiple occurrences with the same standalone file
/// are never raced across threads, then maps each solved tactic back to every matching site.
pub fn discharge_obligations_with_checker<F>(
    obligations: &[BvObligation],
    tactics: &[String],
    workers: usize,
    checker: F,
) -> Result<(Vec<BvSolution>, Vec<BvObligation>)>
where
    F: Fn(&Path) -> Result<bool> + Sync,
{
    discharge_obligations_with_checker_vdec(obligations, tactics, workers, false, checker)
}

/// Variant of [`discharge_obligations_with_checker`] that optionally renders standalone
/// obligation files with VDec imports and `open VDec.High VDec.Transfer`.
pub fn discharge_obligations_with_checker_vdec<F>(
    obligations: &[BvObligation],
    tactics: &[String],
    workers: usize,
    vdec: bool,
    checker: F,
) -> Result<(Vec<BvSolution>, Vec<BvObligation>)>
where
    F: Fn(&Path) -> Result<bool> + Sync,
{
    if obligations.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    // Group obligation indices by `standalone_file` so each file is owned by at most one worker.
    let mut by_file: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, obl) in obligations.iter().enumerate() {
        by_file
            .entry(obl.standalone_file.clone())
            .or_default()
            .push(idx);
    }
    let work_items: Vec<(String, Vec<usize>)> = by_file.into_iter().collect();
    let next_idx = AtomicUsize::new(0);
    let results: Mutex<Vec<(Vec<usize>, Option<(String, u64)>)>> = Mutex::new(Vec::new());
    let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let num_workers = workers.max(1).min(work_items.len());

    std::thread::scope(|s| {
        for _ in 0..num_workers {
            s.spawn(|| {
                loop {
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= work_items.len() {
                        break;
                    }
                    let (ref standalone_str, ref indices) = work_items[i];
                    let representative = &obligations[indices[0]];
                    let standalone_path = Path::new(standalone_str);
                    let mut solved: Option<(String, u64)> = None;

                    for tac in tactics {
                        let rendered =
                            render_standalone_obligation_with_vdec(representative, tac, vdec);
                        if let Err(e) = write_file_atomic(standalone_path, &rendered) {
                            let mut guard = first_err.lock().unwrap();
                            if guard.is_none() {
                                *guard = Some(e);
                            }
                            return;
                        }
                        let started = Instant::now();
                        match checker(standalone_path) {
                            Ok(true) => {
                                let elapsed_ms = started.elapsed().as_millis() as u64;
                                solved = Some((tac.clone(), elapsed_ms));
                                break;
                            }
                            Ok(false) => {}
                            Err(e) => {
                                let mut guard = first_err.lock().unwrap();
                                if guard.is_none() {
                                    *guard = Some(e);
                                }
                                return;
                            }
                        }
                    }

                    if solved.is_none() {
                        // Restore clean `sorry` template so subagents get a fresh file to work on.
                        let clean =
                            render_standalone_obligation_with_vdec(representative, "sorry", vdec);
                        let _ = write_file_atomic(standalone_path, &clean);
                    }
                    results.lock().unwrap().push((indices.clone(), solved));
                }
            });
        }
    });

    if let Some(err) = first_err.into_inner().unwrap() {
        return Err(err);
    }

    let mut solutions: Vec<BvSolution> = Vec::new();
    let mut hard_obligations: Vec<BvObligation> = Vec::new();

    for (indices, outcome) in results.into_inner().unwrap() {
        match outcome {
            Some((tactic, elapsed_ms)) => {
                for idx in indices {
                    let obl = &obligations[idx];
                    solutions.push(BvSolution {
                        id: Some(obl.id.clone()),
                        file: Some(obl.file.clone()),
                        line: obl.line,
                        col: obl.col,
                        tactic: tactic.clone(),
                        elapsed_ms: Some(elapsed_ms),
                        helper_decl: None,
                    });
                }
            }
            None => {
                for idx in indices {
                    hard_obligations.push(obligations[idx].clone());
                }
            }
        }
    }

    solutions.sort_by(|a, b| a.line.cmp(&b.line).then_with(|| a.col.cmp(&b.col)));
    hard_obligations.sort_by(|a, b| a.line.cmp(&b.line).then_with(|| a.col.cmp(&b.col)));
    Ok((solutions, hard_obligations))
}

/// Apply `solutions` to `file_path`, printing a unified diff and atomically writing unless `dry_run`.
pub fn patch_file_with_solutions(
    file_path: &Path,
    solutions: &[BvSolution],
    dry_run: bool,
) -> Result<BvPatchResult> {
    patch_file_with_solutions_with_diff_dest(file_path, solutions, dry_run, false)
}

fn patch_file_with_solutions_with_diff_dest(
    file_path: &Path,
    solutions: &[BvSolution],
    dry_run: bool,
    diff_to_stderr: bool,
) -> Result<BvPatchResult> {
    if !file_path.exists() {
        bail!("lean-sig bv-patch: no such file: {}", file_path.display());
    }
    if is_protected_spec_or_theorems_path(file_path) {
        bail!(
            "lean-sig bv-patch: refusing to modify trusted Spec/Theorems file `{}`",
            file_path.display()
        );
    }
    let original = fs::read_to_string(file_path)
        .with_context(|| format!("failed to read `{}`", file_path.display()))?;
    let result = apply_bv_solutions(&original, solutions)?;
    if result.patched_count > 0 {
        let diff = format_unified_diff(&file_path.display().to_string(), &original, &result.new_text);
        if diff_to_stderr {
            eprint!("{diff}");
        } else {
            print!("{diff}");
        }
        if !dry_run {
            write_file_atomic(file_path, &result.new_text)?;
        }
    }
    Ok(result)
}

/// Dispatch `lean-sig bv-discharge`.
pub fn dispatch_bv_discharge(raw_args: Vec<String>) -> Result<ExitCode> {
    let cli = BvDischargeCli::parse_from(
        std::iter::once("lean-sig bv-discharge".to_string()).chain(raw_args),
    );
    if let Some(ov) = cli.overlay.clone().or_else(env_overlay_dir) {
        enforce_brain_overlay_guard(&ov)?;
    }
    let tactics = parse_tactic_portfolio_with_vdec(cli.tactics.as_deref(), cli.vdec)?;
    let per_tactic_timeout = cli.timeout.unwrap_or(DEFAULT_PER_TACTIC_TIMEOUT_SECS);
    let extract = execute_bv_extract(
        &cli.file,
        cli.out_dir.as_deref(),
        cli.timeout,
        cli.overlay.as_deref(),
        cli.from_diag.as_deref(),
    )?;
    let out_dir = PathBuf::from(&extract.out_dir);
    let overlay_ref = cli.overlay.as_deref();
    let source_file_ref = cli.file.as_path();

    let (solutions, hard_obligations) = discharge_obligations_with_checker_vdec(
        &extract.obligations,
        &tactics,
        cli.workers,
        cli.vdec,
        |standalone_path| {
            run_check_for_standalone(
                standalone_path,
                per_tactic_timeout,
                overlay_ref,
                Some(source_file_ref),
            )
        },
    )?;

    let solutions_json_path = out_dir.join("solutions.json");
    let hard_json_path = out_dir.join("hard_obligations.json");
    write_file_atomic(
        &solutions_json_path,
        &format!("{}\n", serde_json::to_string_pretty(&solutions)?),
    )?;
    write_file_atomic(
        &hard_json_path,
        &format!("{}\n", serde_json::to_string_pretty(&hard_obligations)?),
    )?;

    let mut applied = false;
    if cli.apply && !solutions.is_empty() {
        let patch_res =
            patch_file_with_solutions_with_diff_dest(&cli.file, &solutions, cli.dry_run, cli.json)?;
        applied = !cli.dry_run && patch_res.patched_count > 0;
    }

    let summary = BvDischargeSummary {
        file: cli.file.display().to_string(),
        out_dir: out_dir.display().to_string(),
        total: extract.obligations.len(),
        solved: solutions.len(),
        unsolved: hard_obligations.len(),
        applied,
        solutions_json: solutions_json_path.display().to_string(),
        hard_obligations_json: hard_json_path.display().to_string(),
        solutions,
        hard_obligations,
    };

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!(
            "BV discharge for `{}`: {}/{} solved, {} remaining hard obligation(s).",
            summary.file, summary.solved, summary.total, summary.unsolved
        );
        println!("  solutions:        {}", summary.solutions_json);
        println!("  hard obligations: {}", summary.hard_obligations_json);
        if cli.apply {
            if cli.dry_run {
                println!("  patch:            dry-run only (file unchanged)");
            } else if summary.applied {
                println!("  patch:            applied {} proof(s) to `{}`", summary.solved, summary.file);
            } else {
                println!("  patch:            no solutions to apply");
            }
        }
    }

    Ok(ExitCode::SUCCESS)
}

/// Dispatch `lean-sig bv-patch`.
pub fn dispatch_bv_patch(raw_args: Vec<String>) -> Result<ExitCode> {
    let cli = BvPatchCli::parse_from(
        std::iter::once("lean-sig bv-patch".to_string()).chain(raw_args),
    );
    let sol_text = fs::read_to_string(&cli.solutions).with_context(|| {
        format!(
            "failed to read solutions file `{}`",
            cli.solutions.display()
        )
    })?;
    let solutions = parse_solutions_json(&sol_text)?;
    let res = patch_file_with_solutions(&cli.file, &solutions, cli.dry_run)?;
    if cli.dry_run {
        eprintln!(
            "Dry run: would patch {} `bv_oracle` site(s) in `{}` ({} helper decl(s)).",
            res.patched_count,
            cli.file.display(),
            res.helper_decls_inserted
        );
    } else {
        eprintln!(
            "Patched {} `bv_oracle` site(s) in `{}` ({} helper decl(s)).",
            res.patched_count,
            cli.file.display(),
            res.helper_decls_inserted
        );
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parse_raw_lean_and_leansig_diagnostics_with_json_escaping() {
        let diag = r#"
Proofs/BitOps.lean:12:2: info: [bv_oracle] VALIDATED (17ms) JSON:{"id":"obl_01","ms":17,"abstracted":false,"stmt":"∀ (x y : BitVec 64), (x &&& y) ||| (x &&& ~~~y) = x","hyps":["h1 : x ≠ 0","h2 : \"quoted\" = \"quoted\""],"decl":"my_mask_lemma","extra_ignored":123}
L25:5 info: [bv_oracle] VALIDATED (42ms) JSON:{"id":"obl_02","ms":42,"abstracted":2,"stmt":"∀ (a : BitVec 8), a + 0 = a","hyps":[]} | trailing flattened note
Proofs/BitOps.lean:30:0: info:
[bv_oracle] VALIDATED (9ms) JSON:{"id":"obl/03","abstracted":true,"stmt":"∀ (b : BitVec 16), b ^^^ b = 0","hyps":["hb : b = b"]}
"#;
        let out_dir = Path::new(".lake/bv_discharge/BitOps");
        let obls = parse_bv_oracle_diagnostics(diag, "Proofs/BitOps.lean", out_dir)
            .expect("parse diagnostics");
        assert_eq!(obls.len(), 3, "{obls:#?}");

        // Raw Lean 0-based col 2 -> 1-based col 3.
        assert_eq!(obls[0].id, "obl_01");
        assert_eq!(obls[0].file, "Proofs/BitOps.lean");
        assert_eq!(obls[0].line, 12);
        assert_eq!(obls[0].col, 3);
        assert_eq!(obls[0].ms, 17);
        assert_eq!(obls[0].abstracted, serde_json::json!(false));
        assert_eq!(
            obls[0].stmt,
            "∀ (x y : BitVec 64), (x &&& y) ||| (x &&& ~~~y) = x"
        );
        assert_eq!(obls[0].hyps.len(), 2);
        assert_eq!(obls[0].hyps[1], serde_json::json!("h2 : \"quoted\" = \"quoted\""));
        assert_eq!(obls[0].decl.as_deref(), Some("my_mask_lemma"));
        assert_eq!(
            obls[0].standalone_file,
            ".lake/bv_discharge/BitOps/bv_obl_obl_01.lean"
        );

        // `lean-sig check` `L25:5` is already 1-based col 5, with trailing flattened note ignored.
        assert_eq!(obls[1].id, "obl_02");
        assert_eq!(obls[1].line, 25);
        assert_eq!(obls[1].col, 5);
        assert_eq!(obls[1].ms, 42);
        assert_eq!(obls[1].abstracted, serde_json::json!(2));

        // Multi-line raw Lean diagnostic with col 0 -> 1-based col 1 and sanitized `/` in id.
        assert_eq!(obls[2].id, "obl/03");
        assert_eq!(obls[2].line, 30);
        assert_eq!(obls[2].col, 1);
        assert_eq!(obls[2].ms, 9);
        assert_eq!(obls[2].abstracted, serde_json::json!(true));
        assert_eq!(
            obls[2].standalone_file,
            ".lake/bv_discharge/BitOps/bv_obl_obl_03.lean"
        );
    }

    #[test]
    fn parse_rejects_malformed_json() {
        let bad = r#"Proofs/Bad.lean:5:2: info: [bv_oracle] VALIDATED (3ms) JSON:{"id":"x", broken}"#;
        let err = parse_bv_oracle_diagnostics(bad, "Proofs/Bad.lean", Path::new("out"))
            .expect_err("malformed JSON must fail");
        assert!(
            format!("{err:#}").contains("failed to parse `[bv_oracle]` JSON payload"),
            "{err:#}"
        );
    }

    #[test]
    fn render_and_write_standalone_obligations() {
        let dir = tempdir().expect("tempdir");
        let diag = r#"L8:3 info: [bv_oracle] VALIDATED (5ms) JSON:{"id":"a1b2c3","ms":5,"abstracted":false,"stmt":"∀ (x : BitVec 32), x + 0 = x","hyps":[]}"#;
        let obls = parse_bv_oracle_diagnostics(diag, "Proofs/Demo.lean", dir.path())
            .expect("parse");
        let obls_json = write_extracted_obligations(dir.path(), &obls).expect("write extracted");
        assert!(obls_json.is_file());

        let standalone_path = Path::new(&obls[0].standalone_file);
        assert!(standalone_path.is_file());
        let lean_src = fs::read_to_string(standalone_path).expect("read standalone");
        assert!(lean_src.contains("Apache License, Version 2.0"));
        assert!(lean_src.contains("\nmodule\n"));
        assert!(lean_src.contains("import ProofLib.BV.Solve\n"));
        assert!(lean_src.contains("import ProofLib.BV.KernelSat\n"));
        assert!(lean_src.contains("set_option autoImplicit false\n"));
        assert!(lean_src.contains("set_option maxHeartbeats 400000\n"));
        assert!(
            lean_src.contains("theorem bv_obl_a1b2c3 : ∀ (x : BitVec 32), x + 0 = x := by sorry\n"),
            "{lean_src}"
        );

        // Round-trip `obligations.json`.
        let parsed_back: Vec<BvObligation> =
            serde_json::from_str(&fs::read_to_string(&obls_json).unwrap()).unwrap();
        assert_eq!(parsed_back, obls);
    }

    #[test]
    fn reverse_offset_patch_multiple_sites_and_same_line_and_helper_decl() {
        let source = "\
module

import ProofLib.BV.Solve

/-- Doc comment. -/
theorem demo (x y : BitVec 8) : (x = x) ∧ (y = y) ∧ (x + 0 = x) := by
  constructor
  · bv_oracle
  · constructor; bv_oracle; bv_oracle
";
        let solutions = vec![
            BvSolution {
                id: Some("s1".into()),
                file: None,
                line: 8,
                col: 5, // "  · bv_oracle" -> ' ' (1), ' ' (2), '·' (3), ' ' (4), 'b' (5)
                tactic: "bv_solve".into(),
                elapsed_ms: Some(10),
                helper_decl: None,
            },
            BvSolution {
                id: Some("s2".into()),
                file: None,
                line: 9,
                col: 18, // first `bv_oracle` on line 9
                tactic: "decide +kernel".into(),
                elapsed_ms: Some(25),
                helper_decl: None,
            },
            BvSolution {
                id: Some("s3".into()),
                file: None,
                line: 9,
                col: 29, // second `bv_oracle` on line 9
                tactic: "exact demo_helper x".into(),
                elapsed_ms: Some(40),
                helper_decl: Some("private theorem demo_helper (x : BitVec 8) : x + 0 = x := by\n  bv_omega".into()),
            },
        ];

        let res = apply_bv_solutions(source, &solutions).expect("patch should succeed");
        assert_eq!(res.patched_count, 3);
        assert_eq!(res.helper_decls_inserted, 1);

        let expected = "\
module

import ProofLib.BV.Solve

private theorem demo_helper (x : BitVec 8) : x + 0 = x := by
  bv_omega

/-- Doc comment. -/
theorem demo (x y : BitVec 8) : (x = x) ∧ (y = y) ∧ (x + 0 = x) := by
  constructor
  · bv_solve
  · constructor; decide +kernel; exact demo_helper x
";
        assert_eq!(res.new_text, expected);
    }

    #[test]
    fn patch_rejects_drift_and_identifier_substrings() {
        let source = "\
theorem t1 (x : BitVec 8) : x = x := by
  bv_omega
theorem t2 (x : BitVec 8) : x = x := by
  bv_oracle_extra
";
        // Wrong tactic at L2:3 -> drift detected.
        let err1 = apply_bv_solutions(
            source,
            &[BvSolution {
                id: None,
                file: None,
                line: 2,
                col: 3,
                tactic: "bv_solve".into(),
                elapsed_ms: None,
                helper_decl: None,
            }],
        )
        .expect_err("must reject drifted token");
        assert!(format!("{err1:#}").contains("drift detected"), "{err1:#}");

        // `bv_oracle_extra` is a larger identifier -> must refuse.
        let err2 = apply_bv_solutions(
            source,
            &[BvSolution {
                id: None,
                file: None,
                line: 4,
                col: 3,
                tactic: "bv_solve".into(),
                elapsed_ms: None,
                helper_decl: None,
            }],
        )
        .expect_err("must reject identifier prefix");
        assert!(
            format!("{err2:#}").contains("larger identifier"),
            "{err2:#}"
        );

        // Out-of-bounds line -> must refuse.
        let err3 = apply_bv_solutions(
            source,
            &[BvSolution {
                id: None,
                file: None,
                line: 99,
                col: 1,
                tactic: "bv_solve".into(),
                elapsed_ms: None,
                helper_decl: None,
            }],
        )
        .expect_err("must reject out-of-bounds line");
        assert!(format!("{err3:#}").contains("out of bounds"), "{err3:#}");
    }

    #[test]
    fn discharge_parallel_portfolio_separates_solved_and_hard_obligations() {
        let dir = tempdir().expect("tempdir");
        let diag = "\
Proofs/Test.lean:2:2: info: [bv_oracle] VALIDATED (4ms) JSON:{\"id\":\"easy\",\"ms\":4,\"abstracted\":false,\"stmt\":\"∀ x : BitVec 8, x = x\",\"hyps\":[]}
Proofs/Test.lean:4:2: info: [bv_oracle] VALIDATED (8ms) JSON:{\"id\":\"hard\",\"ms\":8,\"abstracted\":true,\"stmt\":\"∀ x : BitVec 64, x * x = x * x\",\"hyps\":[]}
";
        let obls = parse_bv_oracle_diagnostics(diag, "Proofs/Test.lean", dir.path()).unwrap();
        write_extracted_obligations(dir.path(), &obls).unwrap();

        let tactics = vec!["bv_solve".to_string(), "bv_omega".to_string()];
        let (solutions, hard) =
            discharge_obligations_with_checker(&obls, &tactics, 2, |path| {
                let text = fs::read_to_string(path)?;
                Ok(text.contains("bv_obl_easy") && text.contains("by bv_omega"))
            })
            .expect("discharge should succeed");

        assert_eq!(solutions.len(), 1);
        assert_eq!(solutions[0].id.as_deref(), Some("easy"));
        assert_eq!(solutions[0].tactic, "bv_omega");
        assert_eq!(solutions[0].line, 2);
        assert_eq!(solutions[0].col, 3);

        assert_eq!(hard.len(), 1);
        assert_eq!(hard[0].id, "hard");
        // Hard obligation standalone file should be restored to `by sorry`.
        let hard_src = fs::read_to_string(&hard[0].standalone_file).unwrap();
        assert!(hard_src.contains(":= by sorry"), "{hard_src}");
    }

    #[test]
    fn parse_solutions_json_accepts_array_and_map() {
        let arr_json = r#"[{"id":"a","line":3,"col":5,"tactic":"bv_solve"}]"#;
        let arr = parse_solutions_json(arr_json).expect("array solutions");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0].tactic, "bv_solve");

        let map_json = r#"{"a":{"line":3,"col":5,"tactic":"bv_kernel"}}"#;
        let map = parse_solutions_json(map_json).expect("map solutions");
        assert_eq!(map.len(), 1);
        assert_eq!(map[0].id.as_deref(), Some("a"));
        assert_eq!(map[0].tactic, "bv_kernel");
    }

    #[test]
    fn default_out_dir_is_under_dot_lake_never_tmp() {
        let dir = tempdir().expect("tempdir");
        fs::write(dir.path().join("lakefile.lean"), "-- lakefile\n").unwrap();
        let lean_file = dir.path().join("Proofs").join("BitOps.lean");
        fs::create_dir_all(lean_file.parent().unwrap()).unwrap();
        fs::write(&lean_file, "module\n").unwrap();

        let out = default_bv_out_dir(&lean_file);
        assert!(
            out.ends_with(Path::new(".lake").join("bv_discharge").join("BitOps")),
            "unexpected default out_dir: {}",
            out.display()
        );
    }

    #[test]
    fn patch_file_refuses_protected_spec_and_theorems_and_supports_dry_run_and_atomic_write() {
        let dir = tempdir().expect("tempdir");

        // Protected Spec/Top.lean must be refused.
        let spec_file = dir.path().join("Spec").join("Top.lean");
        fs::create_dir_all(spec_file.parent().unwrap()).unwrap();
        fs::write(&spec_file, "theorem t : True := by bv_oracle\n").unwrap();
        let sol = vec![BvSolution {
            id: Some("s1".into()),
            file: None,
            line: 1,
            col: 24,
            tactic: "trivial".into(),
            elapsed_ms: None,
            helper_decl: None,
        }];
        let err = patch_file_with_solutions(&spec_file, &sol, false)
            .expect_err("must refuse protected Spec file");
        assert!(
            format!("{err:#}").contains("refusing to modify trusted Spec/Theorems file"),
            "{err:#}"
        );

        // Normal Proofs/BitOps.lean: dry-run leaves file unchanged; non-dry-run patches atomically.
        let proof_file = dir.path().join("Proofs").join("BitOps.lean");
        fs::create_dir_all(proof_file.parent().unwrap()).unwrap();
        let orig = "theorem t (x : BitVec 8) : x = x := by\n  bv_oracle\n";
        fs::write(&proof_file, orig).unwrap();

        let sol2 = vec![BvSolution {
            id: Some("s2".into()),
            file: None,
            line: 2,
            col: 3,
            tactic: "bv_solve".into(),
            elapsed_ms: Some(12),
            helper_decl: None,
        }];
        let dry = patch_file_with_solutions(&proof_file, &sol2, true).expect("dry run");
        assert_eq!(dry.patched_count, 1);
        assert_eq!(fs::read_to_string(&proof_file).unwrap(), orig);

        let applied = patch_file_with_solutions(&proof_file, &sol2, false).expect("atomic write");
        assert_eq!(applied.patched_count, 1);
        assert_eq!(
            fs::read_to_string(&proof_file).unwrap(),
            "theorem t (x : BitVec 8) : x = x := by\n  bv_solve\n"
        );
    }

    #[test]
    fn extract_from_diag_file_writes_obligations_and_standalone_files() {
        let dir = tempdir().expect("tempdir");
        let lean_file = dir.path().join("Proofs").join("Sample.lean");
        fs::create_dir_all(lean_file.parent().unwrap()).unwrap();
        fs::write(
            &lean_file,
            "theorem t (x : BitVec 8) : x = x := by\n  bv_oracle\n",
        )
        .unwrap();
        let diag_file = dir.path().join("diag.log");
        fs::write(
            &diag_file,
            format!(
                "{}:2:2: info: [bv_oracle] VALIDATED (11ms) JSON:{{\"id\":\"k1\",\"ms\":11,\"abstracted\":false,\"stmt\":\"∀ x : BitVec 8, x = x\",\"hyps\":[]}}\n",
                lean_file.display()
            ),
        )
        .unwrap();
        let out_dir = dir.path().join("out");

        let summary = execute_bv_extract(
            &lean_file,
            Some(&out_dir),
            None,
            None,
            Some(&diag_file),
        )
        .expect("execute_bv_extract");

        assert_eq!(summary.count, 1);
        assert!(Path::new(&summary.obligations_json).is_file());
        assert!(Path::new(&summary.obligations[0].standalone_file).is_file());
    }

    #[test]
    fn bv_discharge_vdec_cli_and_portfolio_selection() {
        let cli = BvDischargeCli::parse_from([
            "lean-sig bv-discharge",
            "Proofs/BitOps.lean",
            "--vdec",
            "--workers",
            "2",
            "--apply",
        ]);
        assert!(cli.vdec);
        assert!(cli.apply);
        assert_eq!(cli.workers, 2);
        assert!(cli.tactics.is_none());

        let vdec_portfolio =
            parse_tactic_portfolio_with_vdec(cli.tactics.as_deref(), cli.vdec).unwrap();
        assert_eq!(
            vdec_portfolio,
            vec![
                "vdec_bv_solve_fast",
                "vdec_tv_pure",
                "vdec_bv_solve",
                "bv_solve",
                "bv_smt",
                "bv_omega",
                "omega",
            ]
        );

        let default_portfolio = parse_tactic_portfolio_with_vdec(None, false).unwrap();
        assert_eq!(
            default_portfolio,
            vec![
                "bv_solve",
                "bv_smt",
                "bv_kernel",
                "grind",
                "bv_omega",
                "decide +kernel",
            ]
        );
        assert_eq!(
            default_portfolio,
            DEFAULT_TACTICS
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );

        // Explicit `--tactics` overrides `--vdec`.
        let overridden =
            parse_tactic_portfolio_with_vdec(Some("bv_omega, omega"), true).unwrap();
        assert_eq!(overridden, vec!["bv_omega", "omega"]);
    }

    #[test]
    fn resolve_bv_smt_prefers_lake_bin_and_falls_back_to_release() {
        let dir = tempdir().expect("tempdir");
        let repo_root = dir.path();
        assert!(resolve_bv_smt_in_repo_root(repo_root).is_none());

        let release_bin = repo_root.join("tools/target/release/bv-smt");
        fs::create_dir_all(release_bin.parent().unwrap()).unwrap();
        fs::write(&release_bin, b"release").unwrap();
        let expected_release = fs::canonicalize(&release_bin).unwrap();
        assert_eq!(
            resolve_bv_smt_in_repo_root(repo_root).as_deref(),
            Some(expected_release.as_path())
        );

        let lake_bin = repo_root.join(".lake/build/bin/bv-smt");
        fs::create_dir_all(lake_bin.parent().unwrap()).unwrap();
        fs::write(&lake_bin, b"lake").unwrap();
        let expected_lake = fs::canonicalize(&lake_bin).unwrap();
        assert_eq!(
            resolve_bv_smt_in_repo_root(repo_root).as_deref(),
            Some(expected_lake.as_path())
        );
    }

    #[test]
    fn resolve_bv_smt_env_respects_existing_env_and_handles_split_packages_and_scratch_dirs() {
        let repo_dir = tempdir().expect("repo tempdir");
        let repo_root = repo_dir.path();
        fs::write(repo_root.join("lakefile.lean"), "-- root lakefile\n").unwrap();

        let lake_bin = repo_root.join(".lake/build/bin/bv-smt");
        fs::create_dir_all(lake_bin.parent().unwrap()).unwrap();
        fs::write(&lake_bin, b"lake").unwrap();
        let expected_lake = fs::canonicalize(&lake_bin).unwrap();

        // Standalone obligation inside a split package lifts to the enclosing repo root.
        let pkg_root = repo_root.join("CaseStudies/Alpha");
        fs::create_dir_all(&pkg_root).unwrap();
        fs::write(pkg_root.join("lakefile.lean"), "-- pkg lakefile\n").unwrap();
        let pkg_standalone = pkg_root.join(".lake/bv_discharge/BitOps/bv_obl_1.lean");
        fs::create_dir_all(pkg_standalone.parent().unwrap()).unwrap();
        fs::write(&pkg_standalone, "module\n").unwrap();

        // Already-set `LEAN_BV_SMT` is never overridden.
        assert_eq!(
            resolve_bv_smt_env_for_paths(Some("/custom/bv-smt"), &[pkg_standalone.as_path()]),
            None
        );
        // Blank `LEAN_BV_SMT` resolves normally.
        assert_eq!(
            resolve_bv_smt_env_for_paths(Some("   "), &[pkg_standalone.as_path()]).as_deref(),
            Some(expected_lake.as_path())
        );
        assert_eq!(
            resolve_bv_smt_env_for_paths(None, &[pkg_standalone.as_path()]).as_deref(),
            Some(expected_lake.as_path())
        );

        // Scratch out-dir outside the repository still locates `bv-smt` via the source file hint,
        // and falls back to `tools/target/release/bv-smt` when `.lake/build/bin/bv-smt` is absent.
        fs::remove_file(&lake_bin).unwrap();
        let release_bin = repo_root.join("tools/target/release/bv-smt");
        fs::create_dir_all(release_bin.parent().unwrap()).unwrap();
        fs::write(&release_bin, b"release").unwrap();
        let expected_release = fs::canonicalize(&release_bin).unwrap();

        let scratch_dir = tempdir().expect("scratch tempdir");
        let scratch_standalone = scratch_dir.path().join("bv_obl_1.lean");
        fs::write(&scratch_standalone, "module\n").unwrap();
        let source_file = pkg_root.join("Proofs/BitOps.lean");
        fs::create_dir_all(source_file.parent().unwrap()).unwrap();
        fs::write(&source_file, "module\n").unwrap();

        assert_eq!(
            resolve_bv_smt_env_for_paths(
                None,
                &[scratch_standalone.as_path(), source_file.as_path()]
            )
            .as_deref(),
            Some(expected_release.as_path())
        );

        // `build_standalone_check_command` forwards `LEAN_BV_SMT` only when resolved.
        let cmd_with = build_standalone_check_command(
            Path::new("/bin/lean-sig"),
            &scratch_standalone,
            60,
            None,
            Some(&expected_release),
        );
        let smt_env_with = cmd_with
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new("LEAN_BV_SMT"))
            .and_then(|(_, v)| v.map(PathBuf::from));
        assert_eq!(smt_env_with.as_deref(), Some(expected_release.as_path()));

        let cmd_without = build_standalone_check_command(
            Path::new("/bin/lean-sig"),
            &scratch_standalone,
            60,
            None,
            None,
        );
        assert!(
            cmd_without
                .get_envs()
                .all(|(k, _)| k != std::ffi::OsStr::new("LEAN_BV_SMT"))
        );
    }

    #[test]
    fn render_standalone_obligation_vdec_imports_and_opens() {
        let obl = BvObligation {
            id: "flag_eq_1".into(),
            file: "Proofs/Flags.lean".into(),
            line: 10,
            col: 3,
            ms: 4,
            abstracted: serde_json::json!(false),
            stmt: "∀ a b : BitVec 64, Arm64.ConditionHolds .EQ (Carbon.subPState a b) = (a == b)"
                .into(),
            hyps: Vec::new(),
            decl: Some("flag_eq_1".into()),
            standalone_file: "/tmp/bv_obl_flag_eq_1.lean".into(),
        };

        // Non-VDec rendering keeps minimal BV imports (`ProofLib.BV.Solve` re-exports `bv_smt`)
        // and no VDec opens.
        let plain = render_standalone_obligation(&obl, "bv_solve");
        assert!(plain.contains("import ProofLib.BV.Solve\n"));
        assert!(plain.contains("import ProofLib.BV.KernelSat\n"));
        assert!(!plain.contains("ProofLib.VDec.High.Fuse"));
        assert!(!plain.contains("open VDec.High VDec.Transfer"));

        let direct_smt = render_standalone_obligation(&obl, "bv_smt");
        assert!(direct_smt.contains("import ProofLib.BV.Solve\n"));
        assert!(!direct_smt.contains("ProofLib.VDec.High.Fuse"));
        assert!(direct_smt.contains(":= by bv_smt\n"));

        // Explicit `vdec = true` includes both VDec imports (deduplicated) and opens.
        let with_vdec = render_standalone_obligation_with_vdec(&obl, "omega", true);
        assert_eq!(with_vdec.matches("import ProofLib.BV.Solve\n").count(), 1);
        assert_eq!(
            with_vdec.matches("import ProofLib.VDec.High.Fuse\n").count(),
            1
        );
        assert_eq!(
            with_vdec
                .matches("import ProofLib.VDec.Transfer.AutoEquiv\n")
                .count(),
            1
        );
        assert!(with_vdec.contains("open Arm64 Carbon VDec.High VDec.Transfer\n"));
        assert!(with_vdec.contains("theorem bv_obl_flag_eq_1 :"));

        // Calling `render_standalone_obligation` with a `vdec_*` tactic also includes VDec imports/opens.
        let auto_vdec = render_standalone_obligation(&obl, "vdec_bv_solve_fast");
        assert!(auto_vdec.contains("import ProofLib.VDec.High.Fuse\n"));
        assert!(auto_vdec.contains("import ProofLib.VDec.Transfer.AutoEquiv\n"));
        assert!(auto_vdec.contains("open Arm64 Carbon VDec.High VDec.Transfer\n"));
        assert!(auto_vdec.contains(":= by vdec_bv_solve_fast\n"));
    }
}
