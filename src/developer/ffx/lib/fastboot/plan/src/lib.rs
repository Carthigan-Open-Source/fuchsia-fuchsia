// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Declarative fastboot execution plan intermediate representation (IR).
//!
//! `ffx_fastboot_plan` is the lightweight contract crate shared between manifest/plan producers
//! (such as `ffx_flash_manifest`) and the fastboot plan executor (`ffx_fastboot::flash_target`),
//! allowing both sides to evolve without depending on one another.
//!
//! Plan types (`FlashPlan<F>`, `FlashOp<F>`, `PartitionFlash<F>`) are parameterized over a file
//! handle type `F` (defaulting to [`std::path::PathBuf`]):
//!
//! - When executing a plan against a target, `F` implements [`FlashFile`] so file resolution
//!   (path confinement, archive extraction, or direct host paths) happens lazily only when an
//!   operation actually runs.
//! - When inspecting, serializing, or unit-testing plans without touching disk, `F` can be a pure
//!   data type such as `String` or `PathBuf`.

#![forbid(unsafe_code)]

use ffx_futures::BoxFuture;
use safe_string::TermSafe;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

/// The default OEM command to process staged SSH authorized keys (without the leading `"oem "`
/// prefix).
pub const SSH_OEM_COMMAND: &str = "add-staged-bootloader-file ssh.authorized_keys";

/// Byte length of the fastboot `"oem "` protocol prefix prepended to OEM commands on the wire.
const OEM_PROTOCOL_PREFIX_LEN: usize = "oem ".len();

/// Errors returned while parsing an [`OemFile`] CLI argument.
///
/// Raw input values are preserved in enum fields and escaped with [`TermSafe::from_str_escaped`]
/// when formatted via [`std::fmt::Display`].
#[derive(Error, Debug, PartialEq, Eq)]
pub enum OemFileError {
    #[error(
        "Unrecognized OEM staged file. Expected comma-separated pair: \"<OEM_COMMAND>,<PATH_TO_FILE>\""
    )]
    InvalidOemFile,

    #[error("File does not exist: {}", TermSafe::from_str_escaped(.0))]
    FileDoesNotExist(String),
}

/// Pair of `(oem_command, file_path)` used for `--oem-stage` CLI flags and legacy manifests.
#[derive(Default, Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct OemFile(String, String);

impl OemFile {
    pub fn new(command: String, path: String) -> Self {
        Self(command, path)
    }

    pub fn command(&self) -> &str {
        self.0.as_str()
    }

    pub fn file(&self) -> &str {
        self.1.as_str()
    }
}

impl std::str::FromStr for OemFile {
    type Err = OemFileError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let Some((command, file_str)) = s.split_once(',') else {
            return Err(OemFileError::InvalidOemFile);
        };
        if command.is_empty() || file_str.is_empty() || file_str.contains(',') {
            return Err(OemFileError::InvalidOemFile);
        }

        let file = Path::new(file_str);
        if !file.exists() {
            return Err(OemFileError::FileDoesNotExist(file_str.to_string()));
        }

        Ok(Self(command.to_string(), file.to_string_lossy().to_string()))
    }
}

/// Errors returned while materializing a [`FlashFile`] onto disk.
///
/// Raw paths and entry names are preserved in enum fields and escaped with
/// [`TermSafe::from_str_escaped`] when formatted via [`std::fmt::Display`].
#[derive(Error, Debug)]
pub enum FileResolveError {
    #[error(
        "Failed to canonicalize path {}: {source}",
        TermSafe::from_str_escaped(path.to_string_lossy())
    )]
    CanonicalizePath { path: PathBuf, source: std::io::Error },

    #[error(
        "File path '{}' is outside the allowed directory '{}'",
        TermSafe::from_str_escaped(path.to_string_lossy()),
        TermSafe::from_str_escaped(root.to_string_lossy())
    )]
    PathOutsideDirectory { path: PathBuf, root: PathBuf },

    #[error("File not found in archive: {}", TermSafe::from_str_escaped(file))]
    FileNotFoundInArchive { file: String },

    #[error("Invalid archive file name: {}", TermSafe::from_str_escaped(path.to_string_lossy()))]
    InvalidArchiveFileName { path: PathBuf },

    #[error("Archive extraction failed: {}", TermSafe::from_str_escaped(message))]
    ArchiveExtract { message: String },

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

/// Resolves a logical file reference into a materialized host path on demand.
///
/// `flash_target` invokes [`FlashFile::resolve`] lazily only when an operation
/// actually executes (for example, after a partition's runtime [`VariableCondition`]
/// evaluates to true, or when a locked target requires an unlock credential).
pub trait FlashFile: Send + Sync + std::fmt::Debug {
    /// Materializes the referenced artifact on the host filesystem and returns its path.
    ///
    /// # Lifetime and cleanup ownership
    ///
    /// The returned [`PathBuf`] must remain valid and readable on disk for at least as long as
    /// `self` is alive. The [`FlashFile`] implementation owns cleanup of any temporary files or
    /// directories created during materialization (for example, via an internal RAII `TempDir`),
    /// and callers must treat the returned path as read-only and must not delete it.
    ///
    /// # Concurrency and repeated calls
    ///
    /// Implementations must be safe to call concurrently and repeatedly through `&self`
    /// (consistent with `Send + Sync`), returning a valid path to the same logical artifact on
    /// each invocation (for example, by caching already-extracted archive entries).
    fn resolve(&self) -> BoxFuture<'_, Result<PathBuf, FileResolveError>>;
}

impl FlashFile for PathBuf {
    fn resolve(&self) -> BoxFuture<'_, Result<PathBuf, FileResolveError>> {
        let path = self.clone();
        Box::pin(async move { Ok(path) })
    }
}

impl<F: FlashFile + ?Sized> FlashFile for &F {
    fn resolve(&self) -> BoxFuture<'_, Result<PathBuf, FileResolveError>> {
        (**self).resolve()
    }
}

impl<F: FlashFile + ?Sized> FlashFile for Box<F> {
    fn resolve(&self) -> BoxFuture<'_, Result<PathBuf, FileResolveError>> {
        (**self).resolve()
    }
}

impl<F: FlashFile + ?Sized> FlashFile for Arc<F> {
    fn resolve(&self) -> BoxFuture<'_, Result<PathBuf, FileResolveError>> {
        (**self).resolve()
    }
}

/// Errors returned when computing inline upload chunk lengths.
///
/// Raw prefix values are preserved in enum fields and escaped with [`TermSafe::from_str_escaped`]
/// when formatted via [`std::fmt::Display`].
#[derive(Error, Debug, PartialEq, Eq)]
pub enum UploadMethodError {
    #[error("Staged upload methods do not chunk data by length")]
    NotInline,

    #[error(
        "Upload prefix '{}' ({} bytes) leaves no room for data within max command size {max_len} ({} bytes available after {OEM_PROTOCOL_PREFIX_LEN}-byte \"oem \" prefix)",
        TermSafe::from_str_escaped(prefix),
        prefix.len(),
        max_len.saturating_sub(OEM_PROTOCOL_PREFIX_LEN)
    )]
    PrefixOverflow { prefix: String, max_len: usize },
}

// Intentionally mirrors `assembly_partitions_config::UploadMethod` so `ffx_fastboot_plan` stays a
// lightweight contract crate without pulling `assembly_partitions_config` (and the assembly/product
// bundle dependency graph) into `ffx_fastboot`.
//
// LINT.IfChange(upload_method)
/// Strategy for uploading an auxiliary file (such as OEM files or SSH keys) to a fastboot target.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UploadMethod {
    /// Stage the file in target RAM, then execute the OEM `command` (without the leading `"oem "`
    /// prefix).
    Staged {
        /// The OEM command to run after staging the data (without the leading `"oem "` prefix).
        command: String,
    },
    /// Base64-encode the file and send chunks embedded in consecutive OEM commands.
    Inline {
        /// The OEM command prefix for each data chunk (without the leading `"oem "` prefix), e.g.
        /// `"my_command append="` produces `"oem my_command append=<base64_data>"`.
        command_prefix: String,
        /// The maximum command length in bytes the device can receive, including the 4-byte
        /// `"oem "` protocol prefix, `command_prefix`, and Base64 payload. The effective limit may
        /// be smaller if the host transmit buffer is smaller.
        command_max_length: usize,
        /// Optional OEM command (without the leading `"oem "` prefix) to send once before the
        /// chunks, e.g. `"my_command init"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        init_command: Option<String>,
        /// Optional OEM command (without the leading `"oem "` prefix) to send once after all
        /// chunks have finished, e.g. `"my_command done"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finalize_command: Option<String>,
    },
}
// LINT.ThenChange(//src/lib/assembly/partitions_config/src/partitions_config.rs:upload_method)

impl UploadMethod {
    /// Calculates the available bytes for Base64 data per inline OEM command.
    pub fn command_data_length(&self, buffer_size: usize) -> Result<usize, UploadMethodError> {
        match self {
            Self::Staged { .. } => Err(UploadMethodError::NotInline),
            Self::Inline { command_prefix, command_max_length, .. } => {
                let effective_max = std::cmp::min(*command_max_length, buffer_size);
                let available = effective_max.saturating_sub(OEM_PROTOCOL_PREFIX_LEN);
                if available <= command_prefix.len() {
                    return Err(UploadMethodError::PrefixOverflow {
                        prefix: command_prefix.clone(),
                        max_len: effective_max,
                    });
                }
                Ok(available - command_prefix.len())
            }
        }
    }
}

/// Predicate comparing a single fastboot variable against an expected value.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VariableCondition {
    pub variable: String,
    pub value: String,
}

/// Runtime target predicate evaluated by `flash_target` for [`FlashOp::When`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TargetCondition {
    /// True when `is-userspace == "yes"`.
    ///
    /// Treats `FastbootError::GetVariableError` (variable absent/unsupported) as `false` and
    /// propagates transport or protocol errors.
    UserspaceFastboot,
    /// True when `is-userspace != "yes"` or `getvar:is-userspace` returns
    /// `FastbootError::GetVariableError`.
    ///
    /// Propagates transport or protocol errors rather than treating them as non-userspace.
    NotUserspaceFastboot,
    /// True when `getvar:<variable> == <value>`.
    ///
    /// Propagates all `get_var` errors (including missing-variable `GetVariableError` and
    /// transport/protocol errors).
    VariableEquals(VariableCondition),
}

/// Single partition entry inside a [`FlashOp::FlashPartitions`] batch.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PartitionFlash<F = PathBuf> {
    pub name: String,
    pub image: F,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<VariableCondition>,
}

/// Behavior of [`FlashOp::Unlock`] when the target is already unlocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UnlockMode {
    /// Manifest flash flow (V2+): no-op if already unlocked; if locked and credentials are empty,
    /// fail with `MissingCredentials`; does not emit `UnlockEvent::Done`.
    IfLocked,
    /// Explicit bootloader unlock flow: fail with `AlreadyUnlocked` if not locked, and emit
    /// `UnlockEvent::Done` on success.
    RequireLocked,
}

/// Behavior of [`FlashOp::Lock`] when checking device lock state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LockMode {
    /// Manifest flash flow (V2+ after bootloader phase): no-op if already locked; skips
    /// `vx-unlockable` ephemeral check.
    IfUnlocked,
    /// Explicit bootloader lock flow: fail on `AlreadyLocked` or `vx-unlockable == "ephemeral"`.
    RequireUnlockedAndLockable,
}

/// An ordered, self-contained fastboot execution plan consumed by `ffx_fastboot::flash_target`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FlashPlan<F = PathBuf> {
    /// Optional product name for progress UI (`Some(...)` emits `Event::FlashProduct`;
    /// `None` omits it for non-flash plans such as unlock, boot, lock, or authorize).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_name: Option<String>,
    /// Ordered sequence of fastboot operations to execute.
    pub ops: Vec<FlashOp<F>>,
}

impl<F> FlashPlan<F> {
    pub fn new(product_name: Option<String>, ops: Vec<FlashOp<F>>) -> Self {
        Self { product_name, ops }
    }

    pub fn single(op: FlashOp<F>) -> Self {
        Self { product_name: None, ops: vec![op] }
    }

    /// Returns the total number of partition entries across all [`FlashOp::FlashPartitions`]
    /// operations in this plan (including inside [`FlashOp::When`] blocks).
    pub fn partition_count(&self) -> usize {
        count_partitions(&self.ops)
    }
}

fn count_partitions<F>(ops: &[FlashOp<F>]) -> usize {
    ops.iter()
        .map(|op| match op {
            FlashOp::FlashPartitions(parts) => parts.len(),
            FlashOp::When { ops, .. } => count_partitions(ops),
            _ => 0,
        })
        .sum()
}

/// Declarative fastboot operation executed by `ffx_fastboot::flash_target`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FlashOp<F = PathBuf> {
    /// Verify `hw-revision` (exact or `-` prefix) or `product` in `product_matches`.
    VerifyHardware {
        hw_revision: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        product_matches: Vec<String>,
    },

    /// Fail with `UnlockRequired` if the target is currently locked (V1 manifests).
    RequireUnlocked,

    /// Unlock the target using ATX challenge-response credentials.
    Unlock { credentials: Vec<F>, mode: UnlockMode },

    /// Lock the target (`oem vx-lock`).
    Lock { mode: LockMode },

    /// Flash an ordered batch of partitions.
    ///
    /// Keeping batches explicit preserves GBL async task bracketing and eager streaming
    /// producer-consumer pipelining while enforcing sync points before reboots and OEM ops.
    FlashPartitions(Vec<PartitionFlash<F>>),

    /// Conditionally execute a nested list of operations based on live target variables.
    When { condition: TargetCondition, ops: Vec<FlashOp<F>> },

    /// Ensure `slot` is active (optionally running best-effort `erase("misc")` first).
    ///
    /// Idempotent with respect to the currently active slot tracked within a single
    /// `flash_target` execution: if `slot` matches the most recently activated slot (without an
    /// intervening activation of another slot), the entire op is a no-op and neither
    /// `erase("misc")` nor `set_active` runs (even if `erase_misc` differs). Switching slots
    /// (for example `a -> b -> a`) runs `erase("misc")` (when `erase_misc` is `true`) and
    /// `set_active` again.
    EnsureSlotActive { slot: String, erase_misc: bool },

    /// Reboot into bootloader fastboot and reconnect.
    RebootBootloader,

    /// Reboot into userspace fastboot and reconnect.
    RebootFastboot,

    /// Upload a file using [`UploadMethod::Staged`] or [`UploadMethod::Inline`].
    UploadFile { file: F, method: UploadMethod },

    /// Assemble (if needed) an Android v4 boot image from `zbi` (+ optional `vbmeta`),
    /// stage it into target RAM, and execute `fastboot boot`.
    Boot {
        zbi: F,
        #[serde(default = "Option::default", skip_serializing_if = "Option::is_none")]
        vbmeta: Option<F>,
    },

    /// Send a raw OEM command (without the leading `"oem "` prefix).
    Oem { command: String },

    /// Erase a partition.
    Erase { partition: String, ignore_failure: bool },

    /// Continue normal boot (`fastboot continue`).
    ContinueBoot,
}

#[cfg(test)]
mod test {
    use super::*;
    use std::collections::HashSet;
    use tempfile::NamedTempFile;

    #[fuchsia::test]
    async fn test_pathbuf_and_blanket_and_dyn_flash_file_resolve() {
        let p = PathBuf::from("/tmp/example.img");
        assert_eq!(p.resolve().await.expect("resolve PathBuf"), p);

        // Blanket impl for `&F`
        let p_ref: &PathBuf = &p;
        assert_eq!(p_ref.resolve().await.expect("resolve &PathBuf"), p);

        // Blanket impl for `Box<F>`
        let boxed: Box<PathBuf> = Box::new(p.clone());
        assert_eq!(boxed.resolve().await.expect("resolve Box<PathBuf>"), p);

        // Blanket impl for `Arc<F>`
        let arced: Arc<PathBuf> = Arc::new(p.clone());
        assert_eq!(arced.resolve().await.expect("resolve Arc<PathBuf>"), p);

        // Trait-object impls (`&dyn FlashFile`, `Box<dyn FlashFile>`, `Arc<dyn FlashFile>`)
        let dyn_ref: &dyn FlashFile = &p;
        assert_eq!(dyn_ref.resolve().await.expect("resolve &dyn FlashFile"), p);

        let dyn_box: Box<dyn FlashFile> = Box::new(p.clone());
        assert_eq!(dyn_box.resolve().await.expect("resolve Box<dyn FlashFile>"), p);

        let dyn_arc: Arc<dyn FlashFile> = Arc::new(p.clone());
        assert_eq!(dyn_arc.resolve().await.expect("resolve Arc<dyn FlashFile>"), p);
    }

    #[fuchsia::test]
    fn test_oem_file_from_str_and_json_format() {
        let tmp = NamedTempFile::new().expect("create temp file");
        let path = tmp.path().to_string_lossy().to_string();
        let oem: OemFile = format!("cmd,{path}").parse().expect("parse OemFile");
        assert_eq!(oem.command(), "cmd");
        assert_eq!(oem.file(), path);

        // Empty-part and extra-comma rejection
        assert_eq!("".parse::<OemFile>(), Err(OemFileError::InvalidOemFile));
        assert_eq!("no_comma".parse::<OemFile>(), Err(OemFileError::InvalidOemFile));
        assert_eq!(",".parse::<OemFile>(), Err(OemFileError::InvalidOemFile));
        assert_eq!(format!(",{path}").parse::<OemFile>(), Err(OemFileError::InvalidOemFile));
        assert_eq!("cmd,".parse::<OemFile>(), Err(OemFileError::InvalidOemFile));
        assert_eq!(
            format!("cmd,{path},extra").parse::<OemFile>(),
            Err(OemFileError::InvalidOemFile)
        );
        assert_eq!(
            "cmd,/nonexistent/path/to/file".parse::<OemFile>(),
            Err(OemFileError::FileDoesNotExist("/nonexistent/path/to/file".to_string()))
        );

        // Tuple-struct JSON array format
        let json = serde_json::to_string(&oem).expect("serialize OemFile");
        assert_eq!(json, serde_json::to_string(&["cmd", path.as_str()]).unwrap());
        let parsed: OemFile = serde_json::from_str(&json).expect("deserialize OemFile");
        assert_eq!(parsed, oem);
    }

    #[fuchsia::test]
    fn test_upload_method_command_data_length() {
        let staged = UploadMethod::Staged { command: "foo".to_string() };
        assert_eq!(staged.command_data_length(64), Err(UploadMethodError::NotInline));

        let inline = UploadMethod::Inline {
            command_prefix: "add-key=".to_string(),
            command_max_length: 64,
            init_command: None,
            finalize_command: None,
        };
        // 64 - 4 ("oem ") - 8 ("add-key=") = 52
        assert_eq!(inline.command_data_length(256), Ok(52));
        // Capped by host buffer size: 32 - 4 - 8 = 20
        assert_eq!(inline.command_data_length(32), Ok(20));

        let overflow = UploadMethod::Inline {
            command_prefix: "very-long-prefix".to_string(),
            command_max_length: 16,
            init_command: None,
            finalize_command: None,
        };
        assert_eq!(
            overflow.command_data_length(64),
            Err(UploadMethodError::PrefixOverflow {
                prefix: "very-long-prefix".to_string(),
                max_len: 16,
            })
        );
        // When `buffer_size` is the tighter limit, `max_len` reports `buffer_size`.
        let boundary_err = inline.command_data_length(12).unwrap_err();
        assert_eq!(
            boundary_err,
            UploadMethodError::PrefixOverflow { prefix: "add-key=".to_string(), max_len: 12 }
        );
        let msg = boundary_err.to_string();
        assert!(msg.contains("8 bytes"), "expected prefix byte count in: {msg}");
        assert!(msg.contains("8 bytes available"), "expected available budget in: {msg}");
        assert!(msg.contains("4-byte \"oem \" prefix"), "expected oem prefix overhead in: {msg}");

        // Buffer sizes under 4 saturate cleanly to 0 available bytes (even for empty prefix).
        let empty_prefix = UploadMethod::Inline {
            command_prefix: String::new(),
            command_max_length: 64,
            init_command: None,
            finalize_command: None,
        };
        for small_buf in [0usize, 1, 2, 3, 4] {
            assert_eq!(
                empty_prefix.command_data_length(small_buf),
                Err(UploadMethodError::PrefixOverflow {
                    prefix: String::new(),
                    max_len: small_buf
                })
            );
        }
        assert_eq!(empty_prefix.command_data_length(5), Ok(1));

        let tiny_device_max = UploadMethod::Inline {
            command_prefix: "a".to_string(),
            command_max_length: 3,
            init_command: None,
            finalize_command: None,
        };
        assert_eq!(
            tiny_device_max.command_data_length(64),
            Err(UploadMethodError::PrefixOverflow { prefix: "a".to_string(), max_len: 3 })
        );
    }

    #[fuchsia::test]
    fn test_flash_plan_partition_count_hash_and_full_serde_roundtrip() {
        let plan: FlashPlan<String> = FlashPlan::new(
            Some("fuchsia".to_string()),
            vec![
                FlashOp::VerifyHardware {
                    hw_revision: "board".to_string(),
                    product_matches: vec![],
                },
                FlashOp::VerifyHardware {
                    hw_revision: "board".to_string(),
                    product_matches: vec!["prod".to_string()],
                },
                FlashOp::RequireUnlocked,
                FlashOp::Unlock {
                    credentials: vec!["cred.zip".to_string()],
                    mode: UnlockMode::IfLocked,
                },
                FlashOp::Unlock { credentials: vec![], mode: UnlockMode::RequireLocked },
                FlashOp::FlashPartitions(vec![PartitionFlash {
                    name: "bootloader".to_string(),
                    image: "bl.img".to_string(),
                    condition: None,
                }]),
                FlashOp::When {
                    condition: TargetCondition::NotUserspaceFastboot,
                    ops: vec![
                        FlashOp::FlashPartitions(vec![PartitionFlash {
                            name: "conditional_extra".to_string(),
                            image: "extra.img".to_string(),
                            condition: None,
                        }]),
                        FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: true },
                        FlashOp::RebootBootloader,
                    ],
                },
                FlashOp::When {
                    condition: TargetCondition::UserspaceFastboot,
                    ops: vec![FlashOp::RebootFastboot],
                },
                FlashOp::When {
                    condition: TargetCondition::VariableEquals(VariableCondition {
                        variable: "slot".to_string(),
                        value: "a".to_string(),
                    }),
                    ops: vec![FlashOp::Oem { command: "test-cmd".to_string() }],
                },
                FlashOp::Lock { mode: LockMode::IfUnlocked },
                FlashOp::Lock { mode: LockMode::RequireUnlockedAndLockable },
                FlashOp::FlashPartitions(vec![
                    PartitionFlash {
                        name: "zircon_a".to_string(),
                        image: "z.zbi".to_string(),
                        condition: None,
                    },
                    PartitionFlash {
                        name: "fvm".to_string(),
                        image: "fvm.blk".to_string(),
                        condition: Some(VariableCondition {
                            variable: "var".to_string(),
                            value: "val".to_string(),
                        }),
                    },
                ]),
                FlashOp::UploadFile {
                    file: "oem.bin".to_string(),
                    method: UploadMethod::Staged { command: "stage-cmd".to_string() },
                },
                FlashOp::UploadFile {
                    file: "key.pub".to_string(),
                    method: UploadMethod::Inline {
                        command_prefix: "add-key=".to_string(),
                        command_max_length: 64,
                        init_command: Some("init".to_string()),
                        finalize_command: Some("done".to_string()),
                    },
                },
                FlashOp::Boot { zbi: "z.zbi".to_string(), vbmeta: None },
                FlashOp::Boot { zbi: "z.zbi".to_string(), vbmeta: Some("v.vbmeta".to_string()) },
                FlashOp::Erase { partition: "misc".to_string(), ignore_failure: true },
                FlashOp::ContinueBoot,
            ],
        );

        assert_eq!(plan.partition_count(), 4);
        let serialized = serde_json::to_string(&plan).expect("serialize FlashPlan");
        let roundtripped: FlashPlan<String> =
            serde_json::from_str(&serialized).expect("deserialize FlashPlan");
        assert_eq!(roundtripped, plan);

        // Verify optional fields are omitted when empty/None for compact IR output.
        let compact_verify = serde_json::to_string(&FlashOp::<String>::VerifyHardware {
            hw_revision: "board".to_string(),
            product_matches: vec![],
        })
        .unwrap();
        assert!(!compact_verify.contains("product_matches"), "unexpected field: {compact_verify}");

        let compact_boot = serde_json::to_string(&FlashOp::<String>::Boot {
            zbi: "z.zbi".to_string(),
            vbmeta: None,
        })
        .unwrap();
        assert!(!compact_boot.contains("vbmeta"), "unexpected field: {compact_boot}");

        // Verify `Hash` derives work across the pure-data IR types.
        let mut set = HashSet::new();
        assert!(set.insert(plan.clone()));
        assert!(!set.insert(plan));
        let mut oem_set = HashSet::new();
        assert!(oem_set.insert(OemFile::new("cmd".to_string(), "path".to_string())));
    }

    #[fuchsia::test]
    fn test_error_display_escapes_control_characters() {
        let oem_err = OemFileError::FileDoesNotExist("bad\x1b[31m\npath\x7f".to_string());
        assert_eq!(oem_err.to_string(), "File does not exist: bad\\u{1b}[31m\\npath\\u{7f}");
        assert_eq!(oem_err, OemFileError::FileDoesNotExist("bad\x1b[31m\npath\x7f".to_string()));

        let canon_err = FileResolveError::CanonicalizePath {
            path: PathBuf::from("dir\x1b[2J/file\r"),
            source: std::io::Error::other("io"),
        };
        assert_eq!(canon_err.to_string(), "Failed to canonicalize path dir\\u{1b}[2J/file\\r: io");

        let outside_err = FileResolveError::PathOutsideDirectory {
            path: PathBuf::from("a\x1b[31m"),
            root: PathBuf::from("b\u{009b}H"),
        };
        assert_eq!(
            outside_err.to_string(),
            "File path 'a\\u{1b}[31m' is outside the allowed directory 'b\\u{9b}H'"
        );

        let not_found_err =
            FileResolveError::FileNotFoundInArchive { file: "img\x07.zbi".to_string() };
        assert_eq!(not_found_err.to_string(), "File not found in archive: img\\u{7}.zbi");

        let invalid_name_err =
            FileResolveError::InvalidArchiveFileName { path: PathBuf::from("bad\nentry") };
        assert_eq!(invalid_name_err.to_string(), "Invalid archive file name: bad\\nentry");

        let extract_err =
            FileResolveError::ArchiveExtract { message: "boom\x1b[31m\x00".to_string() };
        assert_eq!(extract_err.to_string(), "Archive extraction failed: boom\\u{1b}[31m\\u{0}");

        let prefix_err =
            UploadMethodError::PrefixOverflow { prefix: "pref\x1b[31m\n".to_string(), max_len: 12 };
        assert_eq!(
            prefix_err.to_string(),
            "Upload prefix 'pref\\u{1b}[31m\\n' (10 bytes) leaves no room for data within max command size 12 (8 bytes available after 4-byte \"oem \" prefix)"
        );
        // Raw field remains intact.
        match prefix_err {
            UploadMethodError::PrefixOverflow { prefix, .. } => {
                assert_eq!(prefix, "pref\x1b[31m\n");
            }
            _ => panic!("expected PrefixOverflow"),
        }
    }
}
