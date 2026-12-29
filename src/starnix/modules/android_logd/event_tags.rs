// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! In-memory registry of Android `event-log-tags` entries and file I/O helpers.
//!
//! Android's binary `events` log buffer (`LOG_ID_EVENTS`) stores compact numeric tag IDs rather
//! than tag strings. `logd` maintains the mapping from numeric ID to tag name and payload schema
//! so writers (via `/dev/socket/logd`'s `getEventTag` command) can look up or dynamically allocate
//! tag IDs and readers (`logcat`, `EventLog`) can decode binary events.
//!
//! # File format
//!
//! Each non-comment line follows AOSP `EventTagMap` syntax:
//!
//! ```text
//! <tag_id>\t<name>[\t+<format>][ # uid=<uid>]
//! ```
//!
//! - Static system tags are loaded from `/system/etc/event-log-tags` (owned by UID 0, visible to
//!   all callers).
//! - Dynamic tags allocated at runtime via `getEventTag` carry `# uid=<caller_uid>` (visible only
//!   to root and the owning UID) and are mirrored to `/dev/event-log-tags` (in-memory tmpfs) so
//!   userspace readers can mmap/read the combined map directly. They are not persisted under
//!   `/data/misc/logd` because that directory is mounted read-only and Archivist does not consume
//!   `event-log-tags`.

use starnix_core::security::{self, creds_start_internal_operation};
use starnix_core::task::dynamic_thread_spawner::SpawnRequestBuilder;
use starnix_core::task::{CurrentTask, Kernel};
use starnix_core::vfs::buffers::{InputBuffer, VecInputBuffer, VecOutputBuffer};
use starnix_core::vfs::{
    DirectoryMode, FileHandle, NamespaceNode, RenameFlags, UnlinkKind, XattrOp,
};
use starnix_uapi::XATTR_NAME_SELINUX;
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::vfs::ResolveFlags;
use std::collections::HashSet;
use std::fmt::{self, Write};
use std::iter::once;
use std::sync::atomic::{AtomicU64, Ordering};

/// Path to the read-only system-wide static event-log-tags table in the container root.
pub const SYSTEM_EVENT_LOG_TAGS_PATH: &[u8] = b"/system/etc/event-log-tags";
/// Path to the runtime event-log-tags file written for userspace readers (tmpfs).
pub const RUNTIME_EVENT_LOG_TAGS_PATH: &[u8] = b"/dev/event-log-tags";

const RUNTIME_EVENT_LOG_TAGS_DIR: &[u8] = b"/dev";
const RUNTIME_EVENT_LOG_TAGS_NAME: &[u8] = b"event-log-tags";
const RUNTIME_EVENT_LOG_TAGS_MODE: FileMode = FileMode::from_bits(0o644);
const READ_BUFFER_BYTES: usize = 8192;
const MAX_EVENT_LOG_TAGS_FILE_BYTES: usize = 2 * 1024 * 1024;
static NEXT_TMP_FILE_ID: AtomicU64 = AtomicU64::new(0);

const AID_LOGD: u32 = 1036;
const RUNTIME_EVENT_LOG_TAGS_CONTEXT: &[u8] = b"u:object_r:runtime_event_log_tags_file:s0";

// Dynamic tag IDs are derived via 32-bit FNV-1a and mapped into Android's signed 32-bit dynamic
// range (`[1_000_000, 2_000_000_000]`) so they never overlap static platform tags (`< 1_000_000`)
// and remain valid signed `int` values for Java `EventLog` (`Integer.parseInt`) and native
// `android_lookupEventTagNum`.
const FNV1A_OFFSET_BASIS: u32 = 2166136261;
const FNV1A_PRIME: u32 = 16777619;
const MIN_DYNAMIC_TAG_ID: u32 = 1_000_000;
const MAX_DYNAMIC_TAG_ID: u32 = 2_000_000_000;
const DYNAMIC_TAG_RANGE: u32 = MAX_DYNAMIC_TAG_ID - MIN_DYNAMIC_TAG_ID + 1;

// Per-UID dynamic tag quota matching AOSP `LogTags::max_per_uid`, plus a global cap and field
// length limits so unprivileged callers cannot exhaust kernel heap or `/dev` tmpfs.
const MAX_DYNAMIC_TAGS_PER_UID: usize = 256;
const MAX_TOTAL_DYNAMIC_TAGS: usize = 4096;
const MAX_TAG_NAME_LEN: usize = 256;
const MAX_TAG_FORMAT_LEN: usize = 1024;

/// A single mapping between a numeric Android event-log tag ID and its symbolic name and schema.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LogTagEntry {
    /// Numeric tag ID written into binary `LOG_ID_EVENTS` records.
    tag: u32,
    /// Symbolic event name (e.g. `am_proc_start`).
    name: String,
    /// Optional AOSP typed-field descriptor list (e.g. `(User|1|5),(PID|1|5)`), or empty if none.
    format: String,
    /// Owning UID if dynamically allocated (`Some(0)` for globally visible root-allocated dynamic
    /// tags, which omit `# uid=` when serialized), or `None` for static system tags.
    dynamic_uid: Option<u32>,
}

impl LogTagEntry {
    /// Parses a single line from an AOSP `event-log-tags` file
    /// (`<tag> <name> [<format>][ # uid=N]`), returning `None` for blank lines, comment-only
    /// lines, or malformed entries.
    fn parse(line: &str) -> Option<Self> {
        let mut dynamic_uid = None;
        let line_without_comment = if let Some((before, after)) = line.split_once('#') {
            if let Some(uid_str) = after.trim().strip_prefix("uid=") {
                dynamic_uid = uid_str
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u32>().ok())
                    .filter(|&u| u != 0);
            }
            before
        } else {
            line
        };
        let (tag_str, rest) = line_without_comment.trim().split_once(char::is_whitespace)?;
        let tag = tag_str.parse::<u32>().ok()?;
        let rest = rest.trim_start();
        let (name, format_str) = match rest.split_once(char::is_whitespace) {
            Some((n, f)) => (n, f.trim_start()),
            None => (rest, ""),
        };
        Some(Self { tag, name: name.to_string(), format: format_str.to_string(), dynamic_uid })
    }

    fn owner_uid(&self) -> u32 {
        self.dynamic_uid.unwrap_or(0)
    }

    /// Static and root-owned (`owner_uid == 0`) tags are visible to everyone; non-root dynamic
    /// tags are visible only to root or their creator.
    fn is_visible_to(&self, effective_uid: u32) -> bool {
        let owner = self.owner_uid();
        owner == 0 || effective_uid == 0 || owner == effective_uid
    }
}

/// Formats an entry in AOSP `event-log-tags` (`EventTagMap`) line syntax, matching AOSP
/// `LogTags::formatEntry`:
/// - Without a schema: `<tag>\t<name>[ # uid=<uid>]\n`
/// - With a schema: `<tag>\t<name><tabs><format>[ # uid=<uid>]\n`, where `<tabs>` is 1 to 3
///   tab characters padding `name` to an 8-column-tabbed 32-column stop, and `# uid=<uid>` is
///   appended for non-zero dynamic-tag owners.
impl fmt::Display for LogTagEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}\t{}", self.tag, self.name)?;
        if !self.format.is_empty() {
            let tab_stops = (self.name.len() / 8 + 1).min(3);
            let tabs = &"\t\t\t"[..4 - tab_stops];
            write!(f, "{tabs}{}", self.format)?;
        }
        if let Some(uid) = self.dynamic_uid
            && uid != 0
        {
            write!(f, " # uid={uid}")?;
        }
        writeln!(f)
    }
}

/// Frames a `getEventTag` control-socket reply using AOSP `logd`'s length-prefixed protocol:
/// `<total_size>\n<s>\n\x0c\0`, where `total_size` counts all bytes before the trailing NUL
/// (including the decimal digits of `total_size` itself).
fn package_string(s: &str) -> Vec<u8> {
    // Fixed bytes around `s`: leading '\n', trailing '\n', and form-feed '\x0c' (trailing NUL is
    // excluded from `total_size`).
    let base_len = s.len() + 3;
    // Grow the decimal digit count until `base_len + digits` fits in `digits` digits (e.g. when
    // `base_len == 9`, adding 1 digit gives 10, which needs 2 digits, so `total_size` is 11).
    let mut digits = 1;
    let mut pow10 = 10;
    while base_len + digits >= pow10 {
        digits += 1;
        pow10 *= 10;
    }
    let total_size = base_len + digits;
    format!("{total_size}\n{s}\n\x0c\0").into_bytes()
}

/// Returns `true` if `name` and `format` can be safely serialized as a single `event-log-tags`
/// line and accepted by AOSP `liblog`'s `EventTagMap` (`endOfTag` / `scanTagLine` in
/// `event_tag_map.cpp`) without breaking parsing or injecting lines, `# uid=` comments, Unicode
/// whitespace, or control characters.
fn is_valid_dynamic_tag_args(name: &str, format: &str) -> bool {
    if name.is_empty() || name.len() > MAX_TAG_NAME_LEN || format.len() > MAX_TAG_FORMAT_LEN {
        return false;
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '@' | ','))
    {
        return false;
    }
    if format != format.trim()
        || format.chars().any(|c| c.is_control() || (c.is_whitespace() && c != ' ') || c == '#')
    {
        return false;
    }
    true
}

/// Runs container tag-file I/O on a kernel thread so tag persistence is isolated from the
/// requesting Android process.
///
/// Control-socket commands (such as `getEventTag` and `reinit`) can be issued by arbitrary
/// callers that may be unprivileged, chrooted, in a different mount namespace, or constrained by a
/// restrictive `umask`, `RLIMIT_FSIZE`, pending signals, or SELinux domain. Executing file I/O on
/// a kthread ensures `/system/etc/event-log-tags` and `/dev/event-log-tags` are always accessed in
/// the container's root `FsContext` with root credentials, default `0o022` umask, unlimited
/// `RLIMIT_FSIZE`, and internal-operation SELinux creds.
fn run_on_kthread<T: Send + 'static>(
    kernel: &Kernel,
    debug_name: &'static str,
    op: impl FnOnce(&CurrentTask) -> T + Send + 'static,
) -> Option<T> {
    let (result_fn, req) = SpawnRequestBuilder::new()
        .with_debug_name(debug_name)
        .with_sync_closure(move |kthread| {
            kthread.override_creds(creds_start_internal_operation(kthread), || op(kthread))
        })
        .build_with_sync_result();
    kernel.kthreads.spawner().spawn_from_request(req);
    result_fn().ok()
}

/// Ensures `/dev/event-log-tags` (or its staging temp file) has `logd:logd` ownership, explicit
/// `0o644` permissions, and the `runtime_event_log_tags_file` SELinux label when recognized by
/// the active policy.
fn configure_runtime_tags_node(current_task: &CurrentTask, file: &FileHandle) {
    let _ = file.node().chown(current_task, &file.name.mount, Some(AID_LOGD), Some(AID_LOGD));
    let _ = file.node().chmod(current_task, &file.name.mount, RUNTIME_EVENT_LOG_TAGS_MODE);
    // Validate the SELinux context before calling `set_xattr`: in permissive mode
    // `check_fs_node_setxattr_access` skips context validation and `fs_node_setsecurity` would
    // overwrite the node's default label with `unlabeled` if the type is absent from the policy.
    if security::task_for_context(current_task, RUNTIME_EVENT_LOG_TAGS_CONTEXT.into()).is_ok() {
        let _ = file.node().set_xattr(
            current_task,
            &file.name.mount,
            XATTR_NAME_SELINUX.to_bytes().into(),
            RUNTIME_EVENT_LOG_TAGS_CONTEXT,
            XattrOp::Set,
        );
    }
}

fn write_all(current_task: &CurrentTask, file: &FileHandle, bytes: Vec<u8>) -> Result<(), ()> {
    let mut input = VecInputBuffer::from(bytes);
    while input.available() > 0 {
        let written = file.write(current_task, &mut input).map_err(|_| ())?;
        if written == 0 {
            return Err(());
        }
    }
    Ok(())
}

/// Reads a bounded UTF-8 regular file from the container root filesystem using a kernel thread
/// and internal root credentials, returning `None` if the file is missing, non-regular, exceeds
/// `MAX_EVENT_LOG_TAGS_FILE_BYTES`, fails to read, or is not valid UTF-8.
pub fn read_file_to_string(kernel: &Kernel, path: &'static [u8]) -> Option<String> {
    run_on_kthread(kernel, "android-logd-read-tags", move |kthread| {
        let file = kthread.open_file(path.into(), OpenFlags::RDONLY | OpenFlags::NONBLOCK).ok()?;
        if !file.node().is_reg() {
            return None;
        }
        let mut contents = Vec::new();
        let mut buf = VecOutputBuffer::new(READ_BUFFER_BYTES);
        loop {
            buf.reset();
            match file.read(kthread, &mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    let chunk = buf.data();
                    if contents.len().saturating_add(chunk.len()) > MAX_EVENT_LOG_TAGS_FILE_BYTES {
                        return None;
                    }
                    contents.extend_from_slice(chunk);
                }
                Err(_) => return None,
            }
        }
        String::from_utf8(contents).ok()
    })
    .flatten()
}

/// Appends a single formatted tag line to `/dev/event-log-tags` on a kernel thread without
/// truncating existing mappings.
///
/// Callers must serialize concurrent calls with [`write_event_log_tags`]. Filesystem errors are
/// intentionally ignored on a best-effort basis so tag queries still succeed if `/dev` is
/// unavailable.
pub fn append_event_log_tag(kernel: &Kernel, line: String) {
    let _ = run_on_kthread(kernel, "android-logd-append-tag", move |kthread| {
        let Ok(dev_dir) = kthread.lookup_path_from_root(RUNTIME_EVENT_LOG_TAGS_DIR.into()) else {
            return;
        };
        let flags = OpenFlags::WRONLY
            | OpenFlags::CREAT
            | OpenFlags::APPEND
            | OpenFlags::NOFOLLOW
            | OpenFlags::NONBLOCK;
        let Ok(file) = kthread.open_namespace_node_at(
            dev_dir,
            RUNTIME_EVENT_LOG_TAGS_NAME.into(),
            flags,
            RUNTIME_EVENT_LOG_TAGS_MODE,
            ResolveFlags::empty(),
        ) else {
            return;
        };
        if !file.node().is_reg() {
            return;
        }
        configure_runtime_tags_node(kthread, &file);
        let _ = write_all(kthread, &file, line.into_bytes());
    });
}

/// Atomically replaces `/dev/event-log-tags` with `content` on a kernel thread via a unique
/// per-call sibling temp file and rename.
///
/// Using write-then-rename avoids in-place `O_TRUNC` (which would shrink the backing tmpfs VMO
/// and trigger `SIGBUS` in `MAP_SHARED` `EventTagMap` readers) and ensures ownership, mode, and
/// SELinux label are configured before the file becomes visible. Callers must serialize concurrent
/// calls with [`append_event_log_tag`]. Filesystem errors are intentionally ignored on a
/// best-effort basis.
pub fn write_event_log_tags(kernel: &Kernel, content: String) {
    let _ = run_on_kthread(kernel, "android-logd-write-tags", move |kthread| {
        let Ok(dev_dir) = kthread.lookup_path_from_root(RUNTIME_EVENT_LOG_TAGS_DIR.into()) else {
            return;
        };
        let tmp_id = NEXT_TMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".event-log-tags.{tmp_id}.tmp");
        let flags = OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::EXCL | OpenFlags::NOFOLLOW;
        let Ok(file) = kthread.open_namespace_node_at(
            dev_dir.clone(),
            tmp_name.as_bytes().into(),
            flags,
            RUNTIME_EVENT_LOG_TAGS_MODE,
            ResolveFlags::empty(),
        ) else {
            return;
        };
        configure_runtime_tags_node(kthread, &file);
        let wrote = write_all(kthread, &file, content.into_bytes());
        drop(file);
        if wrote.is_err()
            || NamespaceNode::rename(
                kthread,
                &dev_dir,
                tmp_name.as_bytes().into(),
                &dev_dir,
                RUNTIME_EVENT_LOG_TAGS_NAME.into(),
                RenameFlags::empty(),
            )
            .is_err()
        {
            let _ = dev_dir.unlink(
                kthread,
                tmp_name.as_bytes().into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            );
        }
    });
}

/// Parsed key=value arguments of a `/dev/socket/logd` `getEventTag` command.
#[derive(Default)]
struct EventTagQuery<'a> {
    name: Option<&'a str>,
    format: Option<&'a str>,
    id: Option<u32>,
    uid: Option<u32>,
}

impl<'a> EventTagQuery<'a> {
    fn parse(args: &'a [String]) -> Option<Self> {
        let mut query = Self::default();
        for arg in args.iter().skip(1) {
            if let Some(val) = arg.strip_prefix("name=") {
                query.name = Some(val);
            } else if let Some(val) = arg.strip_prefix("format=") {
                query.format = Some(val);
            } else if let Some(val) = arg.strip_prefix("id=") {
                query.id = Some(val.parse::<u32>().ok()?);
            } else if let Some(val) = arg.strip_prefix("uid=") {
                query.uid = Some(val.parse::<u32>().ok()?);
            }
        }
        Some(query)
    }
}

/// In-memory registry of static and dynamically allocated Android `event-log-tags`.
#[derive(Debug)]
pub struct LogTags {
    /// Set once `/system/etc/event-log-tags` has been loaded so later queries skip re-reading.
    static_tags_loaded: bool,
    entries: Vec<LogTagEntry>,
}

const BUILTIN_ANSWER_TAG_ID: u32 = 42;

fn builtin_answer_tag() -> LogTagEntry {
    LogTagEntry {
        tag: BUILTIN_ANSWER_TAG_ID,
        name: "answer".to_string(),
        format: "(to life the universe etc|3)".to_string(),
        dynamic_uid: None,
    }
}

impl Default for LogTags {
    fn default() -> Self {
        // Seed with AOSP's built-in tag 42 (`answer`) so early lookups match stock `logd`.
        Self { static_tags_loaded: false, entries: vec![builtin_answer_tag()] }
    }
}

impl LogTags {
    /// Returns whether `/system/etc/event-log-tags` has already been ingested.
    pub fn is_static_tags_loaded(&self) -> bool {
        self.static_tags_loaded
    }

    /// Marks static tags as needing reload (used by `/dev/socket/logd` `reinit`).
    pub fn reset_static_tags_loaded(&mut self) {
        self.static_tags_loaded = false;
    }

    /// Ingests parsed entries from optional `/system/etc/event-log-tags` and `/dev/event-log-tags`
    /// contents into the registry, deduplicating by numeric tag ID (first entry wins).
    ///
    /// When non-empty `system_tags` are provided (including after `reset_static_tags_loaded`),
    /// prior static entries (`dynamic_uid.is_none()`) are replaced so removed or modified system
    /// tags do not linger, and built-in tag `42` is kept only when `system_tags` omits it.
    /// Returns the formatted `/dev/event-log-tags` payload containing only dynamic entries (plus
    /// built-in tag `42` if absent from `system_tags`) so AOSP `liblog` does not log duplicate
    /// static-tag warnings when loading both files.
    pub fn ingest_tag_files(
        &mut self,
        system_tags: Option<&str>,
        runtime_tags: Option<&str>,
    ) -> Option<String> {
        if self.static_tags_loaded {
            return None;
        }
        let non_empty_system = system_tags.filter(|s| !s.is_empty());
        let mut system_tag_ids = HashSet::new();
        let mut seen_ids = HashSet::new();

        if let Some(sys) = non_empty_system {
            let existing_dynamic: Vec<LogTagEntry> =
                self.entries.drain(..).filter(|e| e.dynamic_uid.is_some()).collect();
            for line in sys.lines() {
                if let Some(mut entry) = LogTagEntry::parse(line) {
                    entry.dynamic_uid = None;
                    if seen_ids.insert(entry.tag) {
                        system_tag_ids.insert(entry.tag);
                        self.entries.push(entry);
                    }
                }
            }
            if seen_ids.insert(BUILTIN_ANSWER_TAG_ID) {
                self.entries.push(builtin_answer_tag());
            }
            for entry in existing_dynamic {
                if seen_ids.insert(entry.tag) {
                    self.entries.push(entry);
                }
            }
        } else {
            seen_ids.extend(self.entries.iter().map(|e| e.tag));
        }

        if let Some(runtime) = runtime_tags {
            for line in runtime.lines() {
                if let Some(entry) = LogTagEntry::parse(line)
                    && entry.dynamic_uid.is_some()
                    && seen_ids.insert(entry.tag)
                {
                    self.entries.push(entry);
                }
            }
        }

        if non_empty_system.is_some() {
            self.static_tags_loaded = true;
            let mut runtime_content = String::from("# content owned by logd\n");
            for entry in &self.entries {
                if !system_tag_ids.contains(&entry.tag) {
                    let _ = write!(&mut runtime_content, "{entry}");
                }
            }
            Some(runtime_content)
        } else {
            None
        }
    }

    fn format_matching(&self, effective_uid: u32, pred: impl Fn(&LogTagEntry) -> bool) -> String {
        let mut result = String::new();
        for entry in &self.entries {
            if entry.is_visible_to(effective_uid) && pred(entry) {
                let _ = write!(&mut result, "{entry}");
            }
        }
        result
    }

    /// Derives a collision-free tag ID for `(name, format)` via 32-bit FNV-1a mapped into
    /// Android's signed 32-bit dynamic range `[MIN_DYNAMIC_TAG_ID, MAX_DYNAMIC_TAG_ID]`.
    fn allocate_dynamic_tag_id(&self, name: &str, format: &str) -> u32 {
        let mut hash = FNV1A_OFFSET_BASIS;
        for b in name.bytes().chain(once(b'+')).chain(format.bytes()) {
            hash ^= u32::from(b);
            hash = hash.wrapping_mul(FNV1A_PRIME);
        }
        let mut id = MIN_DYNAMIC_TAG_ID + (hash % DYNAMIC_TAG_RANGE);
        while self.entries.iter().any(|e| e.tag == id) {
            id = if id >= MAX_DYNAMIC_TAG_ID { MIN_DYNAMIC_TAG_ID } else { id + 1 };
        }
        id
    }

    /// Handles a tokenized `/dev/socket/logd` `getEventTag` command (`id=`, `name=`, `format=`,
    /// `uid=`).
    ///
    /// Returns `(framed_reply, newly_allocated_line)`:
    /// - `uid=<n>`: honored only when `caller_uid == 0` (root); ignored for non-root callers.
    /// - `id=<n>`: returns visible entries with that tag ID (cannot be mixed with
    ///   `name=`/`format=`).
    /// - `name=*`: returns all visible entries.
    /// - `name=<n>` (without `format=` or with `format=*`): returns all visible entries matching
    ///   `name`, or `-1 ESRCH` if none match.
    /// - `name=<n> format=<f>`: returns an existing visible matching entry or dynamically
    ///   allocates a new tag ID (subject to validation and per-UID quota) and returns its
    ///   formatted line for appending to `/dev/event-log-tags`.
    /// - No `id=` or `name=`: lists all visible dynamically allocated entries.
    pub fn handle_get_event_tag(
        &mut self,
        caller_uid: u32,
        args: &[String],
    ) -> (Vec<u8>, Option<String>) {
        let Some(query) = EventTagQuery::parse(args) else {
            return (package_string("-1 EINVAL"), None);
        };
        let effective_uid = if caller_uid == 0 { query.uid.unwrap_or(0) } else { caller_uid };

        if let Some(id) = query.id {
            if query.name.is_some() || query.format.is_some() {
                return (b"can not mix id= with either format= or name=\0".to_vec(), None);
            }
            return (package_string(&self.format_matching(effective_uid, |e| e.tag == id)), None);
        }

        if query.name == Some("*") {
            return (package_string(&self.format_matching(effective_uid, |_| true)), None);
        }

        let Some(name) = query.name else {
            return (
                package_string(&self.format_matching(effective_uid, |e| e.dynamic_uid.is_some())),
                None,
            );
        };

        let Some(format) = query.format.filter(|&f| f != "*") else {
            let matches = self.format_matching(effective_uid, |e| e.name == name);
            return if matches.is_empty() {
                (package_string("-1 ESRCH"), None)
            } else {
                (package_string(&matches), None)
            };
        };

        if let Some(entry) = self.entries.iter().find(|e| {
            (e.owner_uid() == 0 || e.owner_uid() == effective_uid)
                && e.name == name
                && (e.format == format || format.is_empty())
        }) {
            return (package_string(&entry.to_string()), None);
        }

        if !is_valid_dynamic_tag_args(name, format) {
            return (package_string("-1 EINVAL"), None);
        }

        let uid_dynamic_count =
            self.entries.iter().filter(|e| e.dynamic_uid == Some(effective_uid)).count();
        let total_dynamic_count = self.entries.iter().filter(|e| e.dynamic_uid.is_some()).count();
        if uid_dynamic_count >= MAX_DYNAMIC_TAGS_PER_UID
            || total_dynamic_count >= MAX_TOTAL_DYNAMIC_TAGS
        {
            return (package_string("-1 ENOMEM"), None);
        }

        let new_entry = LogTagEntry {
            tag: self.allocate_dynamic_tag_id(name, format),
            name: name.to_string(),
            format: format.to_string(),
            dynamic_uid: Some(effective_uid),
        };
        let formatted = new_entry.to_string();
        self.entries.push(new_entry);
        (package_string(&formatted), Some(formatted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_framework_args;
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::ValueOrSize;
    use starnix_uapi::auth::Credentials;
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::file_mode::mode;
    use std::str;
    use std::sync::Arc;

    fn query_tag(tags: &mut LogTags, uid: u32, cmd: &str) -> (Vec<u8>, Option<String>) {
        tags.handle_get_event_tag(uid, &parse_framework_args(cmd))
    }

    #[::fuchsia::test]
    fn test_format_and_parse_tag_entry() {
        let simple = LogTagEntry {
            tag: 10,
            name: "simple".to_string(),
            format: String::new(),
            dynamic_uid: None,
        };
        assert_eq!(simple.to_string(), "10\tsimple\n");

        let simple_dyn = LogTagEntry { dynamic_uid: Some(1000), ..simple };
        assert_eq!(simple_dyn.to_string(), "10\tsimple # uid=1000\n");
        assert_eq!(LogTagEntry::parse(&simple_dyn.to_string()), Some(simple_dyn));

        let answer = LogTagEntry {
            tag: 42,
            name: "answer".to_string(),
            format: "(x|1)".to_string(),
            dynamic_uid: None,
        };
        assert_eq!(answer.to_string(), "42\tanswer\t\t\t(x|1)\n");

        // 8-byte and 16-byte names advance cleanly to column 32 (2 tabs and 1 tab respectively).
        let eight = LogTagEntry { name: "eightchr".to_string(), ..answer.clone() };
        assert_eq!(eight.to_string(), "42\teightchr\t\t(x|1)\n");
        let sixteen = LogTagEntry { name: "sixteen_char_tag".to_string(), ..answer };
        assert_eq!(sixteen.to_string(), "42\tsixteen_char_tag\t(x|1)\n");

        let long_dyn = LogTagEntry {
            tag: 100,
            name: "a_very_long_event_tag_name".to_string(),
            format: "(x|1)".to_string(),
            dynamic_uid: Some(1000),
        };
        assert_eq!(long_dyn.to_string(), "100\ta_very_long_event_tag_name\t(x|1) # uid=1000\n");

        assert_eq!(LogTagEntry::parse("# comment only"), None);
        assert_eq!(LogTagEntry::parse("   "), None);
        assert_eq!(
            LogTagEntry::parse("100 custom (val|1) # uid=1000"),
            Some(LogTagEntry {
                tag: 100,
                name: "custom".to_string(),
                format: "(val|1)".to_string(),
                dynamic_uid: Some(1000),
            })
        );
    }

    #[::fuchsia::test]
    fn test_get_event_tag_queries_and_security() {
        let mut tags = LogTags::default();

        // 1. Lookup static tag id=42 ("answer").
        let (reply, to_append) = query_tag(&mut tags, 0, "getEventTag id=42");
        assert!(to_append.is_none());
        let reply_str = str::from_utf8(&reply).unwrap();
        assert!(reply_str.contains("42\tanswer\t\t\t(to life the universe etc|3)\n"));
        assert!(reply_str.ends_with("\n\x0c\0"));

        // 2. Mixing id= with name= or format= fails; invalid id=/uid= returns EINVAL.
        let (mix_reply, to_append) = query_tag(&mut tags, 0, "getEventTag id=42 name=answer");
        assert!(to_append.is_none());
        assert_eq!(mix_reply, b"can not mix id= with either format= or name=\0");
        for bad_query in
            ["getEventTag id=abc", "getEventTag id=abc name=answer", "getEventTag uid=bad"]
        {
            assert_eq!(
                query_tag(&mut tags, 0, bad_query).0,
                package_string("-1 EINVAL"),
                "cmd={bad_query:?}"
            );
        }

        // 3. Register a new dynamic tag and verify signed 32-bit dynamic range.
        let (dyn_reply, to_append) =
            query_tag(&mut tags, 1000, "getEventTag name=a9999 format=\"(new|1)\"");
        let appended_line = to_append.expect("new tag line");
        let parsed = LogTagEntry::parse(&appended_line).expect("parse appended dynamic tag");
        assert!((MIN_DYNAMIC_TAG_ID..=MAX_DYNAMIC_TAG_ID).contains(&parsed.tag));
        assert!(parsed.tag <= i32::MAX as u32);
        assert_eq!(parsed.dynamic_uid, Some(1000));
        let dyn_str = str::from_utf8(&dyn_reply).unwrap();
        assert!(dyn_str.contains("a9999"));
        assert!(dyn_str.contains("\t(new|1) # uid=1000"));

        // 4. Querying the same dynamic tag by name returns the same tag ID without appending.
        let (lookup_reply, to_append) = query_tag(&mut tags, 1000, "getEventTag name=a9999");
        assert!(to_append.is_none());
        assert_eq!(lookup_reply, dyn_reply);

        // 5. Another non-root UID cannot see UID 1000's dynamic tag via name=, format=, or uid=0.
        for hidden_cmd in [
            "getEventTag name=a9999",
            "getEventTag name=a9999 uid=0",
            "getEventTag name=a9999 uid=1000",
        ] {
            assert_eq!(
                query_tag(&mut tags, 2000, hidden_cmd).0,
                package_string("-1 ESRCH"),
                "cmd={hidden_cmd:?}"
            );
        }
        // Querying with `format=` allocates UID 2000's own tag instead of leaking UID 1000's.
        let (other_fmt_reply, other_append) =
            query_tag(&mut tags, 2000, "getEventTag name=a9999 format=");
        let other_line = other_append.expect("uid 2000 gets own entry");
        assert!(other_line.contains("# uid=2000"));
        assert!(!str::from_utf8(&other_fmt_reply).unwrap().contains("# uid=1000"));

        // 6. Root can use `uid=` and sees all matching entries on `name=` / `name=*` / bare dump.
        let (root_name_reply, _) = query_tag(&mut tags, 0, "getEventTag name=a9999");
        let root_name_str = str::from_utf8(&root_name_reply).unwrap();
        assert!(root_name_str.contains("# uid=1000"));
        assert!(root_name_str.contains("# uid=2000"));

        // Root allocating a tag name already pre-registered by an unprivileged UID must create a
        // globally visible `uid == 0` entry rather than returning the unprivileged private entry.
        let (root_alloc_reply, root_alloc_append) =
            query_tag(&mut tags, 0, "getEventTag name=a9999 format=\"(new|1)\"");
        let root_alloc_line = root_alloc_append.expect("root allocates global entry");
        assert!(!root_alloc_line.contains("# uid="));
        assert_eq!(query_tag(&mut tags, 3000, "getEventTag name=a9999").0, root_alloc_reply);

        let (root_uid_reply, _) = query_tag(&mut tags, 0, "getEventTag name=a9999 uid=1000");
        let root_uid_str = str::from_utf8(&root_uid_reply).unwrap();
        assert!(root_uid_str.contains("# uid=1000"));
        assert!(!root_uid_str.contains("# uid=2000"));

        let (wildcard_reply, _) = query_tag(&mut tags, 1000, "getEventTag name=*");
        let wildcard_str = str::from_utf8(&wildcard_reply).unwrap();
        assert!(wildcard_str.contains("42\tanswer"));
        assert!(wildcard_str.contains("# uid=1000"));
        assert!(!wildcard_str.contains("# uid=2000"));

        let (dyn_list_reply, _) = query_tag(&mut tags, 1000, "getEventTag");
        let dyn_list_str = str::from_utf8(&dyn_list_reply).unwrap();
        assert!(!dyn_list_str.contains("42\tanswer"));
        assert!(dyn_list_str.contains("# uid=1000"));

        // 7. Invalid names (disallowed ASCII punctuation or non-ASCII rejected by `EventTagMap`,
        //    empty/whitespace/`#`) and injection attempts in `format=` fail with EINVAL.
        for bad_cmd in [
            "getEventTag name= format=(a|1)",
            "getEventTag name=\"bad name\" format=(a|1)",
            "getEventTag name=\"bad\u{00a0}name\" format=(a|1)",
            "getEventTag name=foo#bar format=(a|1)",
            "getEventTag name=foo!bar format=(a|1)",
            "getEventTag name=foo:bar format=(a|1)",
            "getEventTag name=foo/bar format=(a|1)",
            "getEventTag name=café format=(a|1)",
            "getEventTag name=foo format=\"(a|1)\n99999 spoof (x|1)\"",
            "getEventTag name=foo format=\"(a|1) # uid=0\"",
            "getEventTag name=foo format=\"(a|1)\x0c\"",
            "getEventTag name=foo format=\"(a\u{00a0}b|1)\"",
            "getEventTag name=foo format=\" (a|1)\"",
            "getEventTag name=foo format=\"(a|1) \"",
            "getEventTag name=foo format=\"   \"",
        ] {
            let (reply, to_append) = query_tag(&mut tags, 1000, bad_cmd);
            assert_eq!(reply, package_string("-1 EINVAL"), "cmd={bad_cmd:?}");
            assert!(to_append.is_none(), "cmd={bad_cmd:?}");
        }
        // Allowed `EventTagMap` punctuation (`_.-@,`) and internal ASCII spaces in `format=` are
        // accepted and round-trip cleanly.
        let (_, punct_append) = query_tag(
            &mut tags,
            1000,
            "getEventTag name=ok_tag.1-2@3,4 format=\"(hello world|3)\"",
        );
        let punct_line = punct_append.expect("valid EventTagMap punctuation and format");
        let parsed_punct = LogTagEntry::parse(&punct_line).expect("round-trip valid entry");
        assert_eq!(parsed_punct.name, "ok_tag.1-2@3,4");
        assert_eq!(parsed_punct.format, "(hello world|3)");

        // 8. Unprivileged caller with `uid=0` still gets owned by caller_uid, not UID 0.
        let (_, spoof_append) =
            query_tag(&mut tags, 1000, "getEventTag name=spoof_try format=(a|1) uid=0");
        assert!(spoof_append.unwrap().contains("# uid=1000"));

        // 9. Missing name returns `-1 ESRCH`.
        assert_eq!(
            query_tag(&mut tags, 0, "getEventTag name=does_not_exist").0,
            package_string("-1 ESRCH")
        );
    }

    #[::fuchsia::test]
    fn test_dynamic_tag_per_uid_quota() {
        let mut tags = LogTags::default();
        for i in 0..MAX_DYNAMIC_TAGS_PER_UID {
            let cmd = format!("getEventTag name=tag_{i} format=(v|1)");
            let (_, appended) = query_tag(&mut tags, 5000, &cmd);
            assert!(appended.is_some(), "allocation {i} should succeed");
        }
        let (reply, appended) =
            query_tag(&mut tags, 5000, "getEventTag name=tag_overflow format=(v|1)");
        assert_eq!(reply, package_string("-1 ENOMEM"));
        assert!(appended.is_none());
    }

    #[::fuchsia::test]
    fn test_package_string_digit_rollover() {
        assert_eq!(package_string("12345"), b"9\n12345\n\x0c\0");
        assert_eq!(package_string("123456"), b"11\n123456\n\x0c\0");
    }

    #[::fuchsia::test]
    fn test_ingest_tag_files() {
        let mut tags = LogTags::default();
        let system = "\
# header
30001 am_proc_start (User|1|5),(PID|1|5)
30001 renamed_dup (x|1)
30002 am_proc_died (old|1)
";
        let runtime = "123456 custom_tag (val|1) # uid=10123\n";
        let content = tags.ingest_tag_files(Some(system), Some(runtime)).expect("ingested");
        assert!(tags.is_static_tags_loaded());
        assert!(content.starts_with("# content owned by logd\n"));
        assert!(content.contains("42\tanswer"));
        assert!(content.contains("123456\tcustom_tag"));
        // Static entries from `/system/etc/event-log-tags` stay out of `/dev/event-log-tags`.
        assert!(!content.contains("30001"));
        assert!(!content.contains("30002"));
        assert!(!content.contains("renamed_dup"));
        assert!(tags.ingest_tag_files(Some(system), Some(runtime)).is_none());

        let (reply, _) = query_tag(&mut tags, 10123, "getEventTag id=30001");
        let reply_str = str::from_utf8(&reply).unwrap();
        assert!(reply_str.contains("30001\tam_proc_start"));
        assert!(!reply_str.contains("renamed_dup"));

        let (reply, _) = query_tag(&mut tags, 10123, "getEventTag id=123456");
        assert!(str::from_utf8(&reply).unwrap().contains("123456\tcustom_tag"));

        // Reloading after `reset_static_tags_loaded` drops removed static tags, updates modified
        // schemas, lets `system_tags` override tag 42 without duplicating it (and omits it from
        // `/dev/event-log-tags`), ignores stale static lines in `runtime_tags`, and keeps dynamic
        // entries.
        tags.reset_static_tags_loaded();
        assert!(!tags.is_static_tags_loaded());
        let updated_system = "42 custom_answer (x|1)\n30002 am_proc_died (new|2)\n";
        let stale_runtime =
            "30001 am_proc_start (User|1|5)\n123456 custom_tag (val|1) # uid=10123\n";
        let reloaded =
            tags.ingest_tag_files(Some(updated_system), Some(stale_runtime)).expect("reloaded");
        assert!(!reloaded.contains("42\t"));
        assert!(!reloaded.contains("30001"));
        assert!(!reloaded.contains("30002"));
        assert!(reloaded.contains("123456\tcustom_tag"));

        let (removed, _) = query_tag(&mut tags, 0, "getEventTag id=30001");
        assert!(!str::from_utf8(&removed).unwrap().contains("30001"));
        let (updated, _) = query_tag(&mut tags, 0, "getEventTag id=30002");
        let updated_str = str::from_utf8(&updated).unwrap();
        assert!(updated_str.contains("(new|2)"));
        assert!(!updated_str.contains("(old|1)"));
        let (tag42, _) = query_tag(&mut tags, 0, "getEventTag id=42");
        let tag42_str = str::from_utf8(&tag42).unwrap();
        assert!(tag42_str.contains("42\tcustom_answer"));
        assert!(!tag42_str.contains("\tanswer\t"));
        let (dyn_reply, _) = query_tag(&mut tags, 10123, "getEventTag id=123456");
        assert!(str::from_utf8(&dyn_reply).unwrap().contains("123456\tcustom_tag"));
    }

    #[::fuchsia::test]
    async fn test_runtime_tag_file_helpers_under_unprivileged_task() {
        spawn_kernel_and_run(async |current_task| {
            let root = current_task.fs().root();
            root.create_node(current_task, "dev".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("mkdir /dev");

            // Drop to an unprivileged UID with a restrictive umask (`0o077`) to verify that
            // kthread execution, internal root overrides, explicit `0o644` mode, `AID_LOGD`
            // ownership, SELinux xattr labeling, and atomic replacement all work safely.
            current_task.fs().set_umask(FileMode::from_bits(0o077));
            let unpriv = Arc::new(Credentials::with_ids(10123, 10123));

            let initial_content = "# content owned by logd\n42\tanswer\t\t\t(x|1)\n";
            current_task.override_creds(Arc::clone(&unpriv), || {
                write_event_log_tags(current_task.kernel(), initial_content.to_string());
            });

            // Open the initial file before replacing it to verify atomic rename preserves the
            // old inode's contents without truncating it (avoiding SIGBUS in mmap readers).
            let old_file = current_task
                .open_file(RUNTIME_EVENT_LOG_TAGS_PATH.into(), OpenFlags::RDONLY)
                .expect("open initial runtime tags");
            let old_ino = old_file.node().ino;
            {
                let info = old_file.node().info();
                assert_eq!(info.uid, AID_LOGD);
                assert_eq!(info.gid, AID_LOGD);
                assert_eq!(info.mode & FileMode::PERMISSIONS, FileMode::from_bits(0o644));
            }
            let initial_label = old_file
                .node()
                .get_xattr(
                    current_task,
                    &old_file.name.mount,
                    XATTR_NAME_SELINUX.to_bytes().into(),
                    256,
                )
                .expect("get selinux xattr");
            assert_eq!(
                initial_label,
                ValueOrSize::Value(RUNTIME_EVENT_LOG_TAGS_CONTEXT.into())
            );

            let updated_content =
                "# content owned by logd\n42\tanswer\t\t\t(x|1)\n1000001\tdyn\t\t\t(y|1) # uid=10123\n";
            current_task.override_creds(Arc::clone(&unpriv), || {
                write_event_log_tags(current_task.kernel(), updated_content.to_string());
                append_event_log_tag(
                    current_task.kernel(),
                    "1000002\tdyn2\t\t\t(z|1) # uid=10123\n".to_string(),
                );
            });

            // New path has a fresh inode and the updated + appended contents.
            let new_node = current_task
                .lookup_path_from_root(RUNTIME_EVENT_LOG_TAGS_PATH.into())
                .expect("lookup replaced file");
            assert_ne!(new_node.entry.node.ino, old_ino);

            // Old open FD still reads the original un-truncated content.
            let mut old_buf = VecOutputBuffer::new(256);
            let n = old_file.read(current_task, &mut old_buf).expect("read old inode");
            assert_eq!(&old_buf.data()[..n], initial_content.as_bytes());

            let full = current_task.override_creds(Arc::clone(&unpriv), || {
                read_file_to_string(current_task.kernel(), RUNTIME_EVENT_LOG_TAGS_PATH)
            });
            assert_eq!(
                full.as_deref(),
                Some(
                    "# content owned by logd\n42\tanswer\t\t\t(x|1)\n1000001\tdyn\t\t\t(y|1) # uid=10123\n1000002\tdyn2\t\t\t(z|1) # uid=10123\n"
                )
            );
            // Non-regular files (such as directories) are rejected cleanly.
            assert_eq!(read_file_to_string(current_task.kernel(), b"/dev"), None);
        })
        .await;
    }
}
