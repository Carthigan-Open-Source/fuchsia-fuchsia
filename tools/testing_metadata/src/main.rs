// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod presubmit;

use anyhow::{Context, Result};
use argh::FromArgs;
use presubmit::{PresubmitDirectoryOutput, PresubmitSource, PresubmitTestOutput};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use valico::json_schema;
use walkdir::WalkDir;

const INPUT_SCHEMA: &str = include_str!("../testing_input.schema.json");

#[derive(FromArgs)]
/// Testing metadata collector tool.
struct Args {
    /// path to the fuchsia directory.
    #[argh(option)]
    fuchsia_dir: PathBuf,

    /// path to the output JSON file.
    #[argh(option)]
    output: PathBuf,

    /// path to the output depfile.
    #[argh(option)]
    depfile: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
struct Coverage {
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subcategory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inherit_tags: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub(crate) struct TestingMetadataSource {
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage: Option<Coverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) presubmit: Option<PresubmitSource>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
struct TestingMetadataDirectoryOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage: Option<Coverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    presubmit: Option<PresubmitDirectoryOutput>,
    parent_directory: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct MetadataOutput {
    metadata: BTreeMap<String, TestingMetadataDirectoryOutput>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    presubmit_tests: Vec<PresubmitTestOutput>,
    version: u32,
}

fn main() -> Result<()> {
    let args: Args = argh::from_env();
    collect_metadata(args)
}

fn collect_metadata(args: Args) -> Result<()> {
    let abs_fuchsia_dir = if args.fuchsia_dir.is_absolute() {
        args.fuchsia_dir.clone()
    } else {
        std::env::current_dir()?.join(&args.fuchsia_dir)
    };

    let abs_fuchsia_dir = fs::canonicalize(&abs_fuchsia_dir)
        .with_context(|| format!("failed to canonicalize fuchsia-dir: {:?}", abs_fuchsia_dir))?;

    let mut metadata_map: HashMap<PathBuf, TestingMetadataSource> = HashMap::new();
    let mut dep_files = Vec::new();

    let ignore_files = HashSet::from(["out", "prebuilt", "third_party"]);

    // Load the schema for validation.
    let mut scope = json_schema::Scope::new();
    let schema_json: serde_json::Value = serde_json::from_str(INPUT_SCHEMA)?;
    let schema = scope
        .compile_and_return(schema_json, false)
        .map_err(|e| anyhow::anyhow!("invalid input schema: {:?}", e))?;

    let mut validation_errors = Vec::new();
    let mut failed_dirs = HashSet::new();
    let mut all_dirs = Vec::new();

    for entry in WalkDir::new(&abs_fuchsia_dir).into_iter().filter_entry(|e| {
        if e.file_type().is_dir() {
            let name = e.file_name().to_string_lossy();
            if e.depth() == 1 && (name.starts_with('.') || ignore_files.contains(name.as_ref())) {
                return false;
            }
        }
        true
    }) {
        let entry = entry.context("failed to read directory entry")?;
        if entry.file_type().is_dir() {
            let rel_dir = entry.path().strip_prefix(&abs_fuchsia_dir)?;
            if rel_dir == Path::new("") {
                all_dirs.push(PathBuf::from(""));
            } else {
                all_dirs.push(rel_dir.to_path_buf());
            }
            continue;
        }
        if entry.file_name() != "TESTING.json5" {
            continue;
        }
        let path = entry.path();
        let rel_dir = path
            .parent()
            .unwrap()
            .strip_prefix(&abs_fuchsia_dir)
            .context("failed to get relative path")?;
        let key = if rel_dir == Path::new("") { PathBuf::from("") } else { rel_dir.to_path_buf() };

        let content =
            fs::read_to_string(path).with_context(|| format!("failed to read {:?}", path))?;
        let json_value: serde_json::Value = match serde_json5::from_str(&content) {
            Ok(v) => v,
            Err(e) => {
                failed_dirs.insert(key);
                validation_errors.push(anyhow::anyhow!("failed to parse {:?}: {e:?}", path));
                continue;
            }
        };

        // Validate the input file against the schema.
        let validate_result = schema.validate(&json_value);
        if !validate_result.is_valid() {
            failed_dirs.insert(key);
            validation_errors.push(anyhow::anyhow!(
                "file {:?} does not match schema: {:?}",
                path,
                validate_result.errors
            ));
            continue;
        }

        let source: TestingMetadataSource = serde_json::from_value(json_value)
            .with_context(|| format!("failed to decode {:?}", path))?;

        metadata_map.insert(key, source);
        let rel_path = path
            .strip_prefix(&abs_fuchsia_dir)
            .context("failed to get relative path for depfile")?;
        if !rel_path.is_absolute() {
            // CQ has a check that depfiles are not absolute. We can add the relative paths from
            // local builds here, but in CQ we have to skip adding depfiles.
            //
            // Fortunately, in CQ we do not modify the TESTING.json5 files directly, and the
            // dependency on build.ninja should be sufficient to ensure that this file is
            // regenerated following a new gn gen.
            dep_files.push(args.fuchsia_dir.join(rel_path));
        }
    }

    let presubmit_tests = match presubmit::resolve_tests(&metadata_map, &failed_dirs) {
        Ok(tests) => tests,
        Err(errors) => {
            validation_errors.extend(errors);
            Vec::new()
        }
    };

    if !validation_errors.is_empty() {
        // Validation failed, join all errors in a string and return.
        return Err(anyhow::anyhow!(
            "validation errors:\n{}",
            validation_errors.iter().map(|e| e.to_string()).collect::<Vec<_>>().join("\n"),
        ));
    }

    let tests_by_dir = presubmit::index_tests_by_dir(&presubmit_tests);

    let mut final_metadata = BTreeMap::new();
    for dir in all_dirs {
        let mut merged_source = TestingMetadataDirectoryOutput::default();
        let mut presubmit: Option<PresubmitDirectoryOutput> = None;

        for component in ancestors(&dir) {
            if let Some(source) = metadata_map.get(component) {
                merged_source.parent_directory = component.to_string_lossy().into_owned();
                merge_metadata(&mut merged_source, source);
                if let Some(source_presubmit) = &source.presubmit {
                    presubmit::merge_directory(
                        &mut presubmit,
                        source_presubmit,
                        component,
                        &tests_by_dir,
                    );
                }
            }
        }
        merged_source.presubmit = presubmit;

        final_metadata.insert(dir.to_string_lossy().into_owned(), merged_source);
    }

    let output_json = MetadataOutput { metadata: final_metadata, presubmit_tests, version: 1 };
    let json_content =
        serde_json::to_string_pretty(&output_json).context("failed to serialize JSON")?;
    if let Some(parent) = args.output.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&args.output, json_content)
        .with_context(|| format!("failed to write output: {:?}", args.output))?;

    let mut depfile_content = format!("{}:", args.output.to_string_lossy());
    // Rebuild the testing list if gn gen is run too.
    dep_files.push(PathBuf::from("build.ninja"));
    dep_files.sort();
    for dep in dep_files {
        depfile_content.push_str(&format!(" {}", dep.to_string_lossy()));
    }
    if let Some(parent) = args.depfile.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&args.depfile, depfile_content)
        .with_context(|| format!("failed to write depfile: {:?}", args.depfile))?;

    Ok(())
}

fn merge_metadata(target: &mut TestingMetadataDirectoryOutput, source: &TestingMetadataSource) {
    if let Some(source_cov) = &source.coverage {
        if target.coverage.is_none() {
            target.coverage = Some(Coverage::default());
        }
        let target_cov = target.coverage.as_mut().unwrap();

        if let Some(cat) = &source_cov.category {
            target_cov.category = Some(cat.clone());
        }
        if let Some(subcat) = &source_cov.subcategory {
            target_cov.subcategory = Some(subcat.clone());
        }
        if let Some(inherit) = source_cov.inherit_tags {
            if !inherit {
                target_cov.tags = None;
            }
        }
        if let Some(tags) = &source_cov.tags {
            if target_cov.tags.is_none() {
                target_cov.tags = Some(Vec::new());
            }
            target_cov.tags.as_mut().unwrap().extend(tags.iter().cloned());
        }
    }
}

/// Returns `dir` and all of its ancestors, starting from the source root ("").
pub(crate) fn ancestors(dir: &Path) -> Vec<&Path> {
    let mut components = Vec::new();
    let mut p = dir;
    while p != Path::new("") && p != Path::new(".") {
        components.push(p);
        p = match p.parent() {
            Some(parent) => parent,
            None => break,
        };
    }
    components.push(Path::new(""));
    components.reverse();
    components
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    const OUTPUT_SCHEMA: &str = include_str!("../testing_metadata.schema.json");

    #[test]
    fn test_integration() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();

        // Create TESTING.json5 at root
        fs::write(
            root.join("TESTING.json5"),
            r#"{
            "coverage": {
                "category": "root_cat",
                "tags": ["tag1"]
            }
        }"#,
        )?;

        // Create a subdirectory with its own TESTING.json5
        let sub = root.join("sub");
        fs::create_dir(&sub)?;
        fs::write(
            sub.join("TESTING.json5"),
            r#"{
            "coverage": {
                "subcategory": "sub_cat",
                "tags": ["tag2"]
            }
        }"#,
        )?;

        // Create another subdirectory without its own TESTING.toml
        let testdir = sub.join("testdir");
        fs::create_dir(&testdir)?;

        let nested = testdir.join("nested");
        fs::create_dir(&nested)?;
        fs::write(
            nested.join("TESTING.json5"),
            r#"{
            "coverage": {
                "category": "nested_cat",
                "subcategory": "nested_subcat",
                "inherit_tags": false,
                "tags": ["nested_tag"]
            }
        }"#,
        )?;

        let output = root.join("out.json");
        let depfile = root.join("out.d");

        let args = Args {
            fuchsia_dir: root.to_path_buf(),
            output: output.clone(),
            depfile: depfile.clone(),
        };

        collect_metadata(args)?;

        let json_content = fs::read_to_string(output)?;
        let result_json: serde_json::Value = serde_json::from_str(&json_content)?;

        let mut scope = json_schema::Scope::new();
        let schema_json: serde_json::Value = serde_json::from_str(OUTPUT_SCHEMA)?;
        let schema = scope
            .compile_and_return(schema_json, false)
            .map_err(|e| anyhow::anyhow!("invalid output schema: {:?}", e))?;
        let validate_result = schema.validate(&result_json);
        if !validate_result.is_valid() {
            panic!("output does not match schema: {:?}", validate_result.errors);
        }

        let result: MetadataOutput = serde_json::from_value(result_json)?;

        let expected_output = r#"
        {
            "version": 1,
            "metadata": {
                "": {
                    "coverage": {
                        "category": "root_cat",
                        "tags": ["tag1"]
                    },
                    "parent_directory": ""
                },
                "sub": {
                    "coverage": {
                        "category": "root_cat",
                        "subcategory": "sub_cat",
                        "tags": ["tag1", "tag2"]
                    },
                    "parent_directory": "sub"
                },
                "sub/testdir": {
                    "coverage": {
                        "category": "root_cat",
                        "subcategory": "sub_cat",
                        "tags": ["tag1", "tag2"]
                    },
                    "parent_directory": "sub"
                },
                "sub/testdir/nested": {
                    "coverage": {
                        "category": "nested_cat",
                        "subcategory": "nested_subcat",
                        "tags": ["nested_tag"]
                    },
                    "parent_directory": "sub/testdir/nested"
                }
            }
        }
        "#;

        let expected: MetadataOutput = serde_json::from_str(expected_output)?;

        assert_eq!(result, expected);

        // Check depfile
        let dep_content = fs::read_to_string(depfile)?;
        assert!(dep_content.contains("TESTING.json5"));

        Ok(())
    }

    #[test]
    fn test_validation_errors() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();

        // Create a valid TESTING.json5
        let valid_dir = root.join("valid");
        fs::create_dir(&valid_dir)?;
        fs::write(
            valid_dir.join("TESTING.json5"),
            r#"{
            "coverage": {
                "category": "valid_cat"
            }
        }"#,
        )?;

        // Create an invalid TESTING.json5 (parse error)
        let invalid_parse_dir = root.join("invalid_parse");
        fs::create_dir(&invalid_parse_dir)?;
        fs::write(
            invalid_parse_dir.join("TESTING.json5"),
            r#"{
            "coverage": {
                "category": "invalid_parse"
            }
            "invalid":
        }"#,
        )?;

        // Create an invalid TESTING.json5 (schema error)
        let invalid_schema_dir = root.join("invalid_schema");
        fs::create_dir(&invalid_schema_dir)?;
        fs::write(
            invalid_schema_dir.join("TESTING.json5"),
            r#"{
            "coverage": {
                "category": 123
            }
        }"#,
        )?;

        let output = root.join("out.json");
        let depfile = root.join("out.d");

        let args = Args {
            fuchsia_dir: root.to_path_buf(),
            output: output.clone(),
            depfile: depfile.clone(),
        };

        let result = collect_metadata(args);
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("validation errors:"));
        assert!(err_msg.contains("failed to parse"));
        assert!(err_msg.contains("does not match schema"));

        Ok(())
    }

    /// Writes `files` (relative path to content) under a new temporary directory.
    fn write_tree(files: &[(&str, &str)]) -> Result<tempfile::TempDir> {
        let temp = tempfile::tempdir()?;
        for (path, content) in files {
            let path = temp.path().join(path);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, content)?;
        }
        Ok(temp)
    }

    /// Runs the tool on `root` and returns its output, validated against the output schema.
    fn run(root: &Path) -> Result<MetadataOutput> {
        let output = root.join("out.json");
        collect_metadata(Args {
            fuchsia_dir: root.to_path_buf(),
            output: output.clone(),
            depfile: root.join("out.d"),
        })?;
        let result_json: serde_json::Value = serde_json::from_str(&fs::read_to_string(output)?)?;
        let mut scope = json_schema::Scope::new();
        let schema = scope
            .compile_and_return(serde_json::from_str(OUTPUT_SCHEMA)?, false)
            .map_err(|e| anyhow::anyhow!("invalid output schema: {:?}", e))?;
        let validate_result = schema.validate(&result_json);
        assert!(validate_result.is_valid(), "invalid output: {:?}", validate_result.errors);
        Ok(serde_json::from_value(result_json)?)
    }

    /// Runs the tool on `root`, expecting it to fail, and returns the error message.
    fn run_err(root: &Path) -> String {
        let result = collect_metadata(Args {
            fuchsia_dir: root.to_path_buf(),
            output: root.join("out.json"),
            depfile: root.join("out.d"),
        });
        result.expect_err("expected validation errors").to_string()
    }

    const ROOT: &str = r#"{
        coverage: { category: "Uncategorized" },
        presubmit: {
            team: "root-team",
        },
    }"#;

    #[test]
    fn test_presubmit() -> Result<()> {
        let temp = write_tree(&[
            ("TESTING.json5", ROOT),
            (
                "src/TESTING.json5",
                r#"{
                presubmit: {
                    tests: [ { targets: [":tests"] } ],
                },
            }"#,
            ),
            (
                "src/wlan/TESTING.json5",
                r#"{
                presubmit: {
                    team: "wlan",
                    tests: [
                        {
                            targets: [
                                "drivers:tests",
                                "//sdk/fidl/fuchsia.wlan:tests",
                                "//src/wlan/lib",
                                "...",
                                "drivers/...",
                                "//third_party/wlan/...",
                            ],
                            paths: ["drivers/**", "lib/*.rs"],
                            external_paths: ["//third_party/wlan/**"],
                            exclude_paths: [],
                        },
                    ],
                },
            }"#,
            ),
            // Only coverage: inherits all presubmit tests.
            ("src/wlan/lib/TESTING.json5", r#"{ coverage: { subcategory: "Lib" } }"#),
            (
                "src/wlan/isolated/TESTING.json5",
                r#"{
                presubmit: {
                    inherit_tests: false,
                    tests: [ { targets: [":isolated_tests"], exclude_paths: ["*.txt"] } ],
                },
            }"#,
            ),
            (
                "src/wlan/no_tests/TESTING.json5",
                r#"{
                presubmit: {
                    inherit_tests: false,
                    tests: [],
                },
            }"#,
            ),
            (
                "vendor/google/wlan/TESTING.json5",
                r#"{
                presubmit: {
                    team: "wlan",
                    tests: [
                        {
                            targets: [":internal_tests"],
                            external_paths: ["//src/wlan/**"],
                            exclude_paths: ["**/*.md", "//src/wlan/isolated/**"],
                        },
                    ],
                },
            }"#,
            ),
        ])?;
        let result = run(temp.path())?;

        let strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let default_excludes = strings(presubmit::DEFAULT_EXCLUDE_PATHS);
        assert_eq!(
            result.presubmit_tests,
            vec![
                PresubmitTestOutput {
                    declared_in_directory: "src".into(),
                    team: "root-team".into(),
                    paths: strings(&["//src/**"]),
                    external_paths: vec![],
                    exclude_paths: default_excludes,
                    targets: strings(&["//src:tests"]),
                },
                PresubmitTestOutput {
                    declared_in_directory: "src/wlan".into(),
                    team: "wlan".into(),
                    paths: strings(&["//src/wlan/drivers/**", "//src/wlan/lib/*.rs"]),
                    external_paths: strings(&["//third_party/wlan/**"]),
                    exclude_paths: vec![],
                    targets: strings(&[
                        "//src/wlan/drivers:tests",
                        "//sdk/fidl/fuchsia.wlan:tests",
                        "//src/wlan/lib:lib",
                        "//src/wlan/...",
                        "//src/wlan/drivers/...",
                        "//third_party/wlan/...",
                    ]),
                },
                PresubmitTestOutput {
                    declared_in_directory: "src/wlan/isolated".into(),
                    team: "wlan".into(),
                    paths: strings(&["//src/wlan/isolated/**"]),
                    external_paths: vec![],
                    exclude_paths: strings(&["*.txt"]),
                    targets: strings(&["//src/wlan/isolated:isolated_tests"]),
                },
                PresubmitTestOutput {
                    declared_in_directory: "vendor/google/wlan".into(),
                    team: "wlan".into(),
                    paths: strings(&["//vendor/google/wlan/**"]),
                    external_paths: strings(&["//src/wlan/**"]),
                    exclude_paths: strings(&["**/*.md", "//src/wlan/isolated/**"]),
                    targets: strings(&["//vendor/google/wlan:internal_tests"]),
                },
            ]
        );

        let presubmit = |dir: &str| result.metadata[dir].presubmit.clone();
        let expected = |team: &str, tests: &[usize]| {
            Some(PresubmitDirectoryOutput { team: Some(team.into()), tests: tests.to_vec() })
        };
        assert_eq!(presubmit(""), expected("root-team", &[]));
        assert_eq!(presubmit("src"), expected("root-team", &[0]));
        assert_eq!(presubmit("src/wlan"), expected("wlan", &[0, 1]));
        assert_eq!(presubmit("src/wlan/lib"), expected("wlan", &[0, 1]));
        assert_eq!(presubmit("src/wlan/isolated"), expected("wlan", &[2]));
        assert_eq!(presubmit("src/wlan/no_tests"), expected("wlan", &[]));
        assert_eq!(presubmit("vendor/google"), expected("root-team", &[]));
        assert_eq!(presubmit("vendor/google/wlan"), expected("wlan", &[3]));
        assert_eq!(result.metadata["src/wlan/lib"].parent_directory, "src/wlan/lib");

        Ok(())
    }

    #[test]
    fn test_presubmit_root_entries() -> Result<()> {
        let temp = write_tree(&[(
            "TESTING.json5",
            r#"{
                presubmit: {
                    team: "root-team",
                    tests: [
                        {
                            targets: [":root_tests", "..."],
                            paths: ["foo/**"],
                        },
                        {
                            targets: ["//..."],
                        },
                    ],
                },
            }"#,
        )])?;
        let result = run(temp.path())?;

        let strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let default_excludes = strings(presubmit::DEFAULT_EXCLUDE_PATHS);
        assert_eq!(
            result.presubmit_tests,
            vec![
                PresubmitTestOutput {
                    declared_in_directory: "".into(),
                    team: "root-team".into(),
                    paths: strings(&["//foo/**"]),
                    external_paths: vec![],
                    exclude_paths: default_excludes.clone(),
                    targets: strings(&["//:root_tests", "//..."]),
                },
                PresubmitTestOutput {
                    declared_in_directory: "".into(),
                    team: "root-team".into(),
                    paths: strings(&["//**"]),
                    external_paths: vec![],
                    exclude_paths: default_excludes,
                    targets: strings(&["//..."]),
                },
            ]
        );
        assert_eq!(
            result.metadata[""].presubmit,
            Some(PresubmitDirectoryOutput { team: Some("root-team".into()), tests: vec![0, 1] })
        );

        Ok(())
    }

    #[test]
    fn test_presubmit_validation_errors() -> Result<()> {
        let temp = write_tree(&[
            (
                "TESTING.json5",
                r#"{ presubmit: { tests: [ { targets: [":root"], paths: ["a**"] } ] } }"#,
            ),
            (
                "no_team/TESTING.json5",
                r#"{ presubmit: { tests: [ { targets: [":t"], paths: ["b**"] } ] } }"#,
            ),
            (
                "bad_globs/TESTING.json5",
                r#"{
                presubmit: {
                    team: "a",
                    tests: [
                        {
                            targets: [":t"],
                            paths: ["src/a**"],
                            external_paths: ["//ext/b**"],
                            exclude_paths: ["rel/c**", "//abs/d**"],
                        },
                    ],
                },
            }"#,
            ),
        ])?;
        let err = run_err(temp.path());

        for expected in [
            "//TESTING.json5: presubmit tests have no owning team",
            "//TESTING.json5: presubmit.tests[0]: invalid glob \"a**\"",
            "//no_team/TESTING.json5: presubmit tests have no owning team",
            "//no_team/TESTING.json5: presubmit.tests[0]: invalid glob \"b**\"",
            "//bad_globs/TESTING.json5: presubmit.tests[0]: invalid glob \"src/a**\"",
            "//bad_globs/TESTING.json5: presubmit.tests[0]: invalid glob \"//ext/b**\"",
            "//bad_globs/TESTING.json5: presubmit.tests[0]: invalid glob \"rel/c**\"",
            "//bad_globs/TESTING.json5: presubmit.tests[0]: invalid glob \"//abs/d**\"",
        ] {
            assert!(err.contains(expected), "missing {expected:?} in:\n{err}");
        }

        Ok(())
    }

    #[test]
    fn test_failed_ancestor_suppresses_cascading_missing_team() -> Result<()> {
        let temp = write_tree(&[
            ("broken_parent/TESTING.json5", r#"{ invalid json5 "#),
            (
                "broken_parent/child/TESTING.json5",
                r#"{ presubmit: { tests: [ { targets: [":t"], paths: ["bad**"] } ] } }"#,
            ),
            ("schema_bad_parent/TESTING.json5", r#"{ presubmit: { unknown_field: true } }"#),
            (
                "schema_bad_parent/child/TESTING.json5",
                r#"{ presubmit: { tests: [ { targets: [":t"] } ] } }"#,
            ),
            ("unrelated/TESTING.json5", r#"{ presubmit: { tests: [ { targets: [":t"] } ] } }"#),
        ])?;
        let err = run_err(temp.path());

        assert!(err.contains("failed to parse"), "missing parse error in:\n{err}");
        assert!(err.contains("does not match schema"), "missing schema error in:\n{err}");
        assert!(
            !err.contains(
                "//broken_parent/child/TESTING.json5: presubmit tests have no owning team"
            ),
            "should suppress cascading missing-team error for descendant of unparseable file:\n{err}"
        );
        assert!(
            err.contains(
                "//broken_parent/child/TESTING.json5: presubmit.tests[0]: invalid glob \"bad**\""
            ),
            "should still validate globs in descendant of broken file:\n{err}"
        );
        assert!(
            !err.contains(
                "//schema_bad_parent/child/TESTING.json5: presubmit tests have no owning team"
            ),
            "should suppress cascading missing-team error for descendant of schema-invalid file:\n{err}"
        );
        assert!(
            err.contains("//unrelated/TESTING.json5: presubmit tests have no owning team"),
            "should still report missing team for unrelated directory:\n{err}"
        );

        Ok(())
    }

    #[test]
    fn test_presubmit_schema_errors() -> Result<()> {
        for (name, presubmit) in [
            ("empty_targets", r#"{ tests: [ { targets: [] } ] }"#),
            ("missing_targets", r#"{ tests: [ { paths: ["**"] } ] }"#),
            ("empty_paths", r#"{ tests: [ { targets: [":a"], paths: [] } ] }"#),
            ("bare_relative_target", r#"{ tests: [ { targets: ["lib"] } ] }"#),
            ("bare_relative_subdir_target", r#"{ tests: [ { targets: ["a/b"] } ] }"#),
            ("toolchain", r#"{ tests: [ { targets: ["//a:b(//build/toolchain:host_x64)"] } ] }"#),
            ("empty_root_target", r#"{ tests: [ { targets: ["//"] } ] }"#),
            ("extra_leading_slash_target", r#"{ tests: [ { targets: ["///foo:bar"] } ] }"#),
            ("extra_leading_slash_root_target", r#"{ tests: [ { targets: ["///:tests"] } ] }"#),
            ("bazel_repo_target", r#"{ tests: [ { targets: ["@@//src/foo:tests"] } ] }"#),
            ("bazel_named_repo_target", r#"{ tests: [ { targets: ["@repo//foo:bar"] } ] }"#),
            ("root_at_target", r#"{ tests: [ { targets: ["//@foo:bar"] } ] }"#),
            ("parent_target", r#"{ tests: [ { targets: ["../a:b"] } ] }"#),
            ("parent_target_name", r#"{ tests: [ { targets: ["//a/..:b"] } ] }"#),
            ("parent_target_only", r#"{ tests: [ { targets: ["..:b"] } ] }"#),
            ("parent_after_colon", r#"{ tests: [ { targets: [":../foo"] } ] }"#),
            ("parent_after_colon_abs", r#"{ tests: [ { targets: ["//a:../foo"] } ] }"#),
            ("parent_only_after_colon", r#"{ tests: [ { targets: [":.."] } ] }"#),
            ("dot_target", r#"{ tests: [ { targets: ["."] } ] }"#),
            ("dot_rel_target", r#"{ tests: [ { targets: ["./foo:tests"] } ] }"#),
            ("dot_abs_target", r#"{ tests: [ { targets: ["//./foo:tests"] } ] }"#),
            ("dot_after_colon", r#"{ tests: [ { targets: [":./foo"] } ] }"#),
            ("empty_segment_target", r#"{ tests: [ { targets: ["//a//b:c"] } ] }"#),
            ("multiple_colons", r#"{ tests: [ { targets: ["//a:b:c"] } ] }"#),
            ("empty_target_name", r#"{ tests: [ { targets: ["a:"] } ] }"#),
            ("trailing_slash_target", r#"{ tests: [ { targets: ["//a/"] } ] }"#),
            ("extra_slash_recursive", r#"{ tests: [ { targets: ["///..."] } ] }"#),
            ("leading_slash_recursive", r#"{ tests: [ { targets: ["/..."] } ] }"#),
            ("repo_recursive", r#"{ tests: [ { targets: ["@repo//..."] } ] }"#),
            ("dot_recursive", r#"{ tests: [ { targets: ["./..."] } ] }"#),
            ("parent_recursive", r#"{ tests: [ { targets: ["../..."] } ] }"#),
            ("abs_dot_recursive", r#"{ tests: [ { targets: ["//./..."] } ] }"#),
            ("nested_recursive", r#"{ tests: [ { targets: ["//a/.../..."] } ] }"#),
            ("mid_recursive", r#"{ tests: [ { targets: ["//a/.../b"] } ] }"#),
            ("colon_after_recursive", r#"{ tests: [ { targets: ["//a/...:b"] } ] }"#),
            ("recursive_in_target_name", r#"{ tests: [ { targets: ["//a:..."] } ] }"#),
            ("rel_recursive_in_target_name", r#"{ tests: [ { targets: [":..."] } ] }"#),
            ("parent_path", r#"{ tests: [ { targets: [":a"], paths: ["../**"] } ] }"#),
            ("dot_path", r#"{ tests: [ { targets: [":a"], paths: ["./**"] } ] }"#),
            ("dot_segment_path", r#"{ tests: [ { targets: [":a"], paths: ["a/./b"] } ] }"#),
            ("empty_segment_path", r#"{ tests: [ { targets: [":a"], paths: ["a//b"] } ] }"#),
            ("absolute_path", r#"{ tests: [ { targets: [":a"], paths: ["//a/**"] } ] }"#),
            (
                "relative_external",
                r#"{ tests: [ { targets: [":a"], external_paths: ["a/**"] } ] }"#,
            ),
            (
                "extra_leading_slash_external",
                r#"{ tests: [ { targets: [":a"], external_paths: ["///vendor/**"] } ] }"#,
            ),
            (
                "dot_external",
                r#"{ tests: [ { targets: [":a"], external_paths: ["//./vendor/**"] } ] }"#,
            ),
            (
                "empty_segment_external",
                r#"{ tests: [ { targets: [":a"], external_paths: ["//a//b"] } ] }"#,
            ),
            ("parent_exclude", r#"{ tests: [ { targets: [":a"], exclude_paths: ["../**"] } ] }"#),
            ("dot_exclude", r#"{ tests: [ { targets: [":a"], exclude_paths: ["./foo"] } ] }"#),
            (
                "dot_abs_exclude",
                r#"{ tests: [ { targets: [":a"], exclude_paths: ["//./vendor/**"] } ] }"#,
            ),
            (
                "extra_leading_slash_exclude",
                r#"{ tests: [ { targets: [":a"], exclude_paths: ["///vendor/**"] } ] }"#,
            ),
            // Restricting environments is not supported.
            ("environments", r#"{ tests: [ { targets: [":a"], environments: ["vim3_env"] } ] }"#),
            ("empty_team", r#"{ team: "" }"#),
            ("unknown_field", r#"{ inherit: true }"#),
        ] {
            let temp = write_tree(&[(
                "vendor/x/TESTING.json5",
                &format!(r#"{{ presubmit: {presubmit} }}"#),
            )])?;
            let err = run_err(temp.path());
            assert!(err.contains("does not match schema"), "{name}: unexpected error:\n{err}");
        }

        // Teams are not declared in TESTING.json5 files.
        let temp = write_tree(&[(
            "TESTING.json5",
            r#"{ teams: [ { name: "a", email: "a@example.com" } ] }"#,
        )])?;
        let err = run_err(temp.path());
        assert!(err.contains("does not match schema"), "teams: unexpected error:\n{err}");
        Ok(())
    }
}
