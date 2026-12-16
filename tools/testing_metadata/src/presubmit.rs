// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::{TestingMetadataSource, ancestors};

pub(crate) const DEFAULT_PATHS: &[&str] = &["**"];
pub(crate) const DEFAULT_EXCLUDE_PATHS: &[&str] = &["**/*.md", "**/OWNERS", "**/TESTING.json5"];

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub(crate) struct PresubmitTestSource {
    /// Empty means `DEFAULT_PATHS`. The schema rejects an explicit empty list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) external_paths: Vec<String>,
    /// None means `DEFAULT_EXCLUDE_PATHS`, while an empty list excludes nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) exclude_paths: Option<Vec<String>>,
    pub(crate) targets: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub(crate) struct PresubmitSource {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) team: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) inherit_tests: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) tests: Vec<PresubmitTestSource>,
}

/// The effective presubmit configuration of a directory.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub(crate) struct PresubmitDirectoryOutput {
    /// The team owning the directory, inherited from the nearest ancestor that sets one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) team: Option<String>,
    /// Indices into `MetadataOutput::presubmit_tests` that apply to files in this directory.
    pub(crate) tests: Vec<usize>,
}

/// A presubmit test entry with defaults applied and paths and labels made absolute.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct PresubmitTestOutput {
    /// The directory containing the TESTING.json5 file declaring this entry.
    pub(crate) declared_in_directory: String,
    /// The team owning this entry.
    pub(crate) team: String,
    /// Absolute globs (starting with "//") of files that trigger this entry.
    pub(crate) paths: Vec<String>,
    /// Absolute globs (starting with "//") of files outside `declared_in_directory` that trigger
    /// this entry.
    pub(crate) external_paths: Vec<String>,
    /// Globs of files that never trigger this entry. Relative globs are matched against paths
    /// relative to `declared_in_directory` for files under it, and relative to the source root
    /// otherwise.
    pub(crate) exclude_paths: Vec<String>,
    /// Absolute labels ("//path:name") of tests or GN groups, or recursive Bazel patterns
    /// ("//path/...").
    pub(crate) targets: Vec<String>,
}

/// Maps each directory declaring presubmit tests to the indices of its tests.
pub(crate) fn index_tests_by_dir(tests: &[PresubmitTestOutput]) -> HashMap<&str, Vec<usize>> {
    let mut tests_by_dir: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, test) in tests.iter().enumerate() {
        tests_by_dir.entry(test.declared_in_directory.as_str()).or_default().push(index);
    }
    tests_by_dir
}

/// Merges a directory's presubmit configuration into the accumulated output for a directory.
pub(crate) fn merge_directory(
    target: &mut Option<PresubmitDirectoryOutput>,
    source: &PresubmitSource,
    dir: &Path,
    tests_by_dir: &HashMap<&str, Vec<usize>>,
) {
    let target = target.get_or_insert_with(Default::default);
    if let Some(team) = &source.team {
        target.team = Some(team.clone());
    }
    if source.inherit_tests == Some(false) {
        target.tests.clear();
    }
    if let Some(indices) = tests_by_dir.get(dir.to_string_lossy().as_ref()) {
        target.tests.extend_from_slice(indices);
    }
}

/// Validates the `presubmit` sections of all TESTING.json5 files, and returns the presubmit test
/// entries with defaults applied and paths and labels made absolute, sorted by declaring
/// directory.
///
/// Missing-team errors are suppressed for directories that have an ancestor in `failed_dirs`,
/// since that ancestor failed to parse or validate and may have declared a `presubmit.team`.
pub(crate) fn resolve_tests(
    metadata_map: &HashMap<PathBuf, TestingMetadataSource>,
    failed_dirs: &HashSet<PathBuf>,
) -> Result<Vec<PresubmitTestOutput>, Vec<anyhow::Error>> {
    let mut errors = Vec::new();
    let mut dirs: Vec<&PathBuf> = metadata_map.keys().collect();
    dirs.sort();

    let mut tests = Vec::new();
    for dir in dirs {
        let Some(presubmit) = &metadata_map[dir].presubmit else { continue };
        let file = display_file(dir);
        let dir_str = dir.to_string_lossy();

        if presubmit.tests.is_empty() {
            continue;
        }
        let team = match effective_team(metadata_map, dir) {
            Some(team) => team,
            None => {
                if !has_failed_ancestor(failed_dirs, dir) {
                    errors.push(anyhow::anyhow!(
                        "{file}: presubmit tests have no owning team, set `presubmit.team` in \
                         this file or in a parent directory"
                    ));
                }
                String::new()
            }
        };

        for (i, entry) in presubmit.tests.iter().enumerate() {
            let context = format!("{file}: presubmit.tests[{i}]");
            let paths = if entry.paths.is_empty() {
                DEFAULT_PATHS.iter().map(|s| s.to_string()).collect()
            } else {
                entry.paths.clone()
            };
            let exclude_paths = entry
                .exclude_paths
                .clone()
                .unwrap_or_else(|| DEFAULT_EXCLUDE_PATHS.iter().map(|s| s.to_string()).collect());

            for (glob, anchoring) in paths
                .iter()
                .map(|g| (g, GlobAnchoring::Relative))
                .chain(entry.external_paths.iter().map(|g| (g, GlobAnchoring::Absolute)))
                .chain(exclude_paths.iter().map(|g| (g, GlobAnchoring::Any)))
            {
                if let Err(err) = validate_glob(glob, anchoring) {
                    errors.push(anyhow::anyhow!("{context}: {err}"));
                }
            }

            let resolved_paths: Vec<String> =
                paths.iter().map(|glob| resolve_glob(&dir_str, glob)).collect();

            let mut targets = Vec::new();
            for target in &entry.targets {
                match resolve_target(&dir_str, target) {
                    Some(resolved) => targets.push(resolved),
                    None => errors.push(anyhow::anyhow!("{context}: invalid target {target:?}")),
                }
            }

            tests.push(PresubmitTestOutput {
                declared_in_directory: dir_str.to_string(),
                team: team.clone(),
                paths: resolved_paths,
                external_paths: entry.external_paths.clone(),
                exclude_paths,
                targets,
            });
        }
    }

    if errors.is_empty() { Ok(tests) } else { Err(errors) }
}

/// Returns the source-absolute path of the TESTING.json5 file in `dir`, for error messages.
fn display_file(dir: &Path) -> String {
    if dir.as_os_str().is_empty() {
        "//TESTING.json5".to_string()
    } else {
        format!("//{}/TESTING.json5", dir.display())
    }
}

/// Returns whether `path` is a non-empty slash-separated path without empty, `.` or `..` segments.
fn is_valid_path_segments(path: &str) -> bool {
    !path.is_empty()
        && path.split('/').all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// Returns whether `path` is a non-empty slash-separated label path without empty, `.`, `..` or
/// `...` segments.
fn is_valid_label_segments(path: &str) -> bool {
    !path.is_empty()
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && !matches!(segment, "." | ".." | "..."))
}

/// Allowed anchoring for a glob field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlobAnchoring {
    Relative,
    Absolute,
    Any,
}

/// Checks that `glob` has canonical path segments, the allowed anchoring, and valid glob syntax.
fn validate_glob(glob: &str, anchoring: GlobAnchoring) -> anyhow::Result<()> {
    let path = if let Some(rest) = glob.strip_prefix("//") {
        if anchoring == GlobAnchoring::Relative {
            anyhow::bail!("glob {glob:?} must be relative");
        }
        rest
    } else if glob.starts_with('/') {
        anyhow::bail!("invalid glob {glob:?}");
    } else {
        if anchoring == GlobAnchoring::Absolute {
            anyhow::bail!("glob {glob:?} must start with \"//\"");
        }
        glob
    };

    if !is_valid_path_segments(path) {
        anyhow::bail!("invalid glob {glob:?}");
    }

    glob::Pattern::new(glob).map_err(|e| anyhow::anyhow!("invalid glob {glob:?}: {e}"))?;
    Ok(())
}

/// Makes a glob relative to `dir` absolute, starting with "//".
fn resolve_glob(dir: &str, glob: &str) -> String {
    if dir.is_empty() { format!("//{glob}") } else { format!("//{dir}/{glob}") }
}

/// Makes a recursive Bazel target pattern (`...`, `sub/...`, `//...`, `//path/...`) relative to
/// `dir` absolute.
fn resolve_recursive_pattern(dir: &str, pattern: &str) -> Option<String> {
    if pattern == "..." {
        return Some(if dir.is_empty() { "//...".to_string() } else { format!("//{dir}/...") });
    }
    if pattern == "//..." {
        return Some("//...".to_string());
    }
    let prefix = pattern.strip_suffix("/...")?;
    if let Some(abs) = prefix.strip_prefix("//") {
        if abs.starts_with('@') || !is_valid_label_segments(abs) {
            return None;
        }
        return Some(format!("//{abs}/..."));
    }
    if prefix.starts_with('/') || !is_valid_label_segments(prefix) {
        return None;
    }
    Some(if dir.is_empty() { format!("//{prefix}/...") } else { format!("//{dir}/{prefix}/...") })
}

/// Makes a GN or Bazel label or recursive Bazel pattern relative to `dir` absolute.
///
/// - Recursive Bazel patterns (`...`, `sub/...`, `//...`, `//path/...`) resolve to `//path/...`.
/// - Relative labels must contain `:` (`:name` or `sub:name`), because bare relative names are
///   ambiguous between GN (`sub:sub`) and Bazel (`:name`).
/// - Absolute labels (`//path:name`, `//path`, `//:name`) resolve to `//path:name`.
///
/// Returns None if the target is malformed.
fn resolve_target(dir: &str, target: &str) -> Option<String> {
    if target.is_empty()
        || target.starts_with('@')
        || target.contains(['(', ')'])
        || target.chars().any(char::is_whitespace)
    {
        return None;
    }

    if !target.contains(':') && (target == "..." || target == "//..." || target.ends_with("/...")) {
        return resolve_recursive_pattern(dir, target);
    }

    let (raw_path, explicit_name) = match target.split_once(':') {
        Some((path, name)) => {
            if name.contains(':') || !is_valid_label_segments(name) {
                return None;
            }
            (path, Some(name))
        }
        None => {
            // Bare relative labels without `:` are ambiguous between GN and Bazel.
            if !target.starts_with("//") {
                return None;
            }
            (target, None)
        }
    };

    let abs_path = if let Some(abs) = raw_path.strip_prefix("//") {
        if abs.starts_with('@') || (!abs.is_empty() && !is_valid_label_segments(abs)) {
            return None;
        }
        abs.to_string()
    } else if raw_path.starts_with('/') {
        return None;
    } else if raw_path.is_empty() {
        dir.to_string()
    } else {
        if !is_valid_label_segments(raw_path) {
            return None;
        }
        if dir.is_empty() { raw_path.to_string() } else { format!("{dir}/{raw_path}") }
    };

    // As in GN and Bazel, an absolute label without a name refers to the target named after its
    // directory.
    let name = match explicit_name {
        Some(name) => name,
        None => abs_path.rsplit('/').next().unwrap_or_default(),
    };
    if name.is_empty() {
        return None;
    }
    Some(format!("//{abs_path}:{name}"))
}

/// Returns whether any ancestor of `dir` failed to parse or validate.
fn has_failed_ancestor(failed_dirs: &HashSet<PathBuf>, dir: &Path) -> bool {
    ancestors(dir).into_iter().any(|component| failed_dirs.contains(component))
}

/// Returns the team owning `dir`, from the nearest TESTING.json5 that sets `presubmit.team`.
fn effective_team(
    metadata_map: &HashMap<PathBuf, TestingMetadataSource>,
    dir: &Path,
) -> Option<String> {
    ancestors(dir)
        .into_iter()
        .rev()
        .filter_map(|component| metadata_map.get(component)?.presubmit.as_ref()?.team.clone())
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    #[cfg(unix)]
    use std::ffi::OsStr;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn test_validate_glob() {
        assert!(validate_glob("**", GlobAnchoring::Relative).is_ok());
        assert!(validate_glob("drivers/**", GlobAnchoring::Relative).is_ok());
        assert!(validate_glob("//src/**", GlobAnchoring::Relative).is_err());

        assert!(validate_glob("//src/**", GlobAnchoring::Absolute).is_ok());
        assert!(validate_glob("src/**", GlobAnchoring::Absolute).is_err());

        assert!(validate_glob("**/*.md", GlobAnchoring::Any).is_ok());
        assert!(validate_glob("//src/foo/**", GlobAnchoring::Any).is_ok());
        assert!(validate_glob("/src/**", GlobAnchoring::Any).is_err());
        assert!(validate_glob("///src/**", GlobAnchoring::Any).is_err());
        assert!(validate_glob("./src/**", GlobAnchoring::Any).is_err());
        assert!(validate_glob("src/a**", GlobAnchoring::Any).is_err());
    }

    #[test]
    fn test_resolve_target() {
        assert_eq!(resolve_target("src/foo", ":tests").as_deref(), Some("//src/foo:tests"));
        assert_eq!(resolve_target("src/foo", "bar:tests").as_deref(), Some("//src/foo/bar:tests"));
        assert_eq!(resolve_target("src/foo", "//a/b:c").as_deref(), Some("//a/b:c"));
        assert_eq!(resolve_target("src/foo", "//a/b").as_deref(), Some("//a/b:b"));
        assert_eq!(resolve_target("src/foo", "//:tests").as_deref(), Some("//:tests"));
        assert_eq!(resolve_target("src/foo", "//a/b:sub/test").as_deref(), Some("//a/b:sub/test"));
        assert_eq!(resolve_target("", ":tests").as_deref(), Some("//:tests"));
        assert_eq!(resolve_target("", "foo:tests").as_deref(), Some("//foo:tests"));

        // Recursive Bazel target patterns.
        assert_eq!(resolve_target("src/foo", "...").as_deref(), Some("//src/foo/..."));
        assert_eq!(resolve_target("src/foo", "bar/...").as_deref(), Some("//src/foo/bar/..."));
        assert_eq!(resolve_target("", "...").as_deref(), Some("//..."));
        assert_eq!(resolve_target("", "bar/...").as_deref(), Some("//bar/..."));
        assert_eq!(resolve_target("src/foo", "//...").as_deref(), Some("//..."));
        assert_eq!(resolve_target("src/foo", "//a/b/...").as_deref(), Some("//a/b/..."));

        for invalid in [
            "",
            "//",
            ":",
            "//:",
            // Bare relative labels without `:` are rejected.
            "bar",
            "bar/baz",
            "a:",
            "//a:",
            "//a/",
            "//a/:b",
            "a/:b",
            "/a:b",
            "///foo:bar",
            "///:tests",
            "@@//src/foo:tests",
            "@repo//foo:bar",
            "//@foo:bar",
            ":../foo",
            "//a:../foo",
            ":..",
            ":.",
            ":./foo",
            "//a:./foo",
            "//a:foo/..",
            "//a:foo/.",
            "./foo:tests",
            "//./foo:tests",
            ".",
            "..",
            "..:b",
            ".:b",
            "//a/..:b",
            "//a/.:b",
            "//a//b:c",
            "a//b:c",
            "//a:b:c",
            ":a:b",
            "//a:/b",
            "//a:b/",
            "//a:b//c",
            "//a:b(//build/toolchain:host_x64)",
            "//a b:c",
            // Malformed recursive patterns.
            "///...",
            "/...",
            "//@foo/...",
            "@repo//...",
            "./...",
            "../...",
            "//./...",
            "//../...",
            "//a//b/...",
            "//a/.../...",
            "//a/.../b",
            "//a/...:b",
            "...:b",
            ":...",
            "//a:...",
            "//a:foo/...",
        ] {
            assert_eq!(resolve_target("src/foo", invalid), None, "expected None for {invalid:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_merge_directory_non_utf8_key_does_not_fall_back_to_root() {
        let root_test = PresubmitTestOutput {
            declared_in_directory: "".into(),
            team: "root".into(),
            paths: vec!["//**".into()],
            external_paths: vec![],
            exclude_paths: vec![],
            targets: vec!["//:root_tests".into()],
        };
        let non_utf8_dir = Path::new(OsStr::from_bytes(b"src/\xff"));
        let non_utf8_test = PresubmitTestOutput {
            declared_in_directory: non_utf8_dir.to_string_lossy().into_owned(),
            team: "sub".into(),
            paths: vec![],
            external_paths: vec![],
            exclude_paths: vec![],
            targets: vec!["//src:sub_tests".into()],
        };
        let tests = vec![root_test, non_utf8_test];
        let tests_by_dir = index_tests_by_dir(&tests);

        let mut output = None;
        let source =
            PresubmitSource { team: Some("sub".into()), inherit_tests: Some(false), tests: vec![] };
        merge_directory(&mut output, &source, non_utf8_dir, &tests_by_dir);
        assert_eq!(
            output,
            Some(PresubmitDirectoryOutput { team: Some("sub".into()), tests: vec![1] })
        );
    }
}
