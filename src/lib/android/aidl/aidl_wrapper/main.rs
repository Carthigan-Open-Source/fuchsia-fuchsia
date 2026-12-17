// Copyright 2024 The Fuchsia Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Error;
use argh::FromArgs;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::Command;

/// Tool that run the aidl tool

/// Arguments for aidl_wrapper.
#[derive(Debug, FromArgs)]
pub struct AidlWrapperArgs {
    /// path to the aidl tool
    #[argh(option)]
    pub aidl_path: PathBuf,

    /// base paths for the library
    #[argh(option)]
    pub base: Vec<PathBuf>,

    /// additional import search paths (-I) that do not contain this library's own sources
    #[argh(option)]
    pub include_base: Vec<PathBuf>,

    /// directory into which the tool will generate the dependencies and package files
    #[argh(option)]
    dependency_dir: PathBuf,

    /// dependency dir of dependencies
    #[argh(option)]
    deps: Vec<PathBuf>,

    /// arguments of the aidl command
    #[argh(option)]
    pub args: Vec<String>,

    /// file containing the input of the aidl command
    #[argh(option)]
    pub inputs_path: PathBuf,

    /// the version of the interface and parcelable
    #[argh(option)]
    version: Option<String>,
}

fn read_file<T>(filename: PathBuf) -> Result<T, Error>
where
    T: FromIterator<String>,
{
    // Open the file in read-only mode.
    let file = File::open(filename)?;
    // Read the file line by line.
    Ok(BufReader::new(file).lines().collect::<Result<T, _>>()?)
}

fn read_path_bufs(filename: PathBuf) -> Result<BTreeSet<PathBuf>, Error> {
    Ok(read_file::<BTreeSet<String>>(filename)?.iter().map(PathBuf::from).collect())
}

fn write_file<'a, T>(filename: PathBuf, content: impl Iterator<Item = T>) -> Result<(), Error>
where
    String: From<T>,
{
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(filename)?
        .write_all(content.map(String::from).collect::<Vec<_>>().join("\n").as_bytes())?;
    Ok(())
}

const DEPS_FILE: &'static str = "deps.d";
const PACKAGE_FILE: &'static str = "aidl_package";
const BASES_FILE: &'static str = "aidl_bases";
const RUST_GLUE_ARGS: &'static str = "aidl_rust_glue_args";
const HASH_FILE: &'static str = ".hash";

fn main() -> Result<(), Error> {
    run(argh::from_env())
}

fn run(opt: AidlWrapperArgs) -> Result<(), Error> {
    let mut packages = BTreeSet::<String>::new();
    let mut dependencies = BTreeSet::<PathBuf>::new();
    for base in opt.base.iter().chain(&opt.include_base) {
        dependencies.insert(base.clone());
    }
    let mut glue_args = vec![];
    for deps in opt.deps {
        for package in read_file::<BTreeSet<String>>(deps.join(PACKAGE_FILE))? {
            glue_args.push("-I".to_owned());
            glue_args.push(package.replace(".", "_"));
        }
        for base in read_file::<BTreeSet<String>>(deps.join(BASES_FILE))? {
            dependencies.insert(base.into());
        }
    }
    for path in read_path_bufs(opt.inputs_path)? {
        let mut hash = None;
        for base in &opt.base {
            if path.starts_with(base) {
                let package = pathdiff::diff_paths(&path, &base)
                    .unwrap()
                    .parent()
                    .unwrap()
                    .to_string_lossy()
                    .replace("/", ".");
                packages.insert(package);
                if opt.version.is_some() {
                    let mut hashes = read_file::<Vec<String>>(base.join(HASH_FILE))?;
                    hash = hashes.pop();
                }
            }
        }
        let mut command = Command::new(&opt.aidl_path);
        // Make aidl generate a dependencies file.
        command.arg("-a");
        for dep in &dependencies {
            command.arg("-I").arg(dep);
        }
        if let Some(version) = &opt.version {
            command.arg(format!("--version={version}"));
        }
        if let Some(hash) = hash {
            command.arg(format!("--hash={hash}"));
        }
        for arg in &opt.args {
            command.arg(arg);
        }
        command.arg(path);
        let output = command.output()?;
        if !output.status.success() {
            anyhow::bail!("aidl failed: {output:?}");
        }
    }

    // Find dependency files in deterministic order, aggregate them, and delete the individual
    // dependencies.
    let mut aggregated_dependency_file = vec![];
    for entry in walkdir::WalkDir::new(&opt.dependency_dir).sort_by_file_name() {
        let entry = entry?;
        let f_name = entry.file_name().to_string_lossy();

        if entry.file_type().is_file() && f_name.ends_with(".d") {
            let file = File::open(entry.path())?;
            aggregated_dependency_file
                .append(&mut BufReader::new(file).lines().collect::<Result<Vec<_>, _>>()?);
            std::fs::remove_file(entry.path())?;
        }
    }
    write_file(opt.dependency_dir.join(PACKAGE_FILE), packages.into_iter())?;
    write_file(opt.dependency_dir.join(RUST_GLUE_ARGS), glue_args.iter().map(|x| x.as_str()))?;
    write_file(opt.dependency_dir.join(DEPS_FILE), aggregated_dependency_file.into_iter())?;
    write_file(
        opt.dependency_dir.join(BASES_FILE),
        dependencies.iter().map(|x| x.to_string_lossy()),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn ancestor_include_base_does_not_pollute_package_or_require_hash() {
        let tmp = tempfile::tempdir().unwrap();
        let include_base = tmp.path().join("aidl");
        let base = include_base.join("aidl_api/v1");
        let pkg_dir = base.join("com/example");
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(base.join(HASH_FILE), "deadbeef\n").unwrap();

        let aidl_file = pkg_dir.join("IFoo.aidl");
        fs::write(&aidl_file, "").unwrap();

        let dep_dir = tmp.path().join("dep");
        fs::create_dir_all(&dep_dir).unwrap();
        let inputs_path = tmp.path().join("aidl_sources");
        fs::write(&inputs_path, format!("{}\n", aidl_file.display())).unwrap();

        run(AidlWrapperArgs {
            aidl_path: PathBuf::from("true"),
            base: vec![base.clone()],
            include_base: vec![include_base.clone()],
            dependency_dir: dep_dir.clone(),
            deps: vec![],
            args: vec![],
            inputs_path,
            version: Some("1".to_owned()),
        })
        .unwrap();

        let packages = read_file::<BTreeSet<String>>(dep_dir.join(PACKAGE_FILE)).unwrap();
        assert_eq!(packages, BTreeSet::from(["com.example".to_owned()]));

        let bases = read_path_bufs(dep_dir.join(BASES_FILE)).unwrap();
        assert_eq!(bases, BTreeSet::from([base, include_base]));
    }

    #[test]
    fn deps_file_aggregation_is_deterministic() {
        let fragments = [
            ("Alpha.d", "alpha.rs : \\\n  Alpha.aidl\n"),
            ("Zeta.d", "zeta.rs : \\\n  Zeta.aidl\n"),
            ("a/Only.d", "a/only.cpp : \\\n  a/Only.aidl\n"),
            ("a/sub/Deep.d", "a/sub/deep.cpp : \\\n  a/sub/Deep.aidl\n"),
            ("b/First.d", "b/first.cpp : \\\n  b/First.aidl\n"),
            ("b/Second.d", "b/second.cpp : \\\n  b/Second.aidl\n"),
        ];

        let run_with_order = |order: &[usize]| -> String {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().join("aidl");
            let pkg_dir = base.join("com/example");
            fs::create_dir_all(&pkg_dir).unwrap();

            let aidl_file = pkg_dir.join("IFoo.aidl");
            fs::write(&aidl_file, "").unwrap();

            let dep_dir = tmp.path().join("dep");
            fs::create_dir_all(&dep_dir).unwrap();
            fs::write(dep_dir.join("keep.rs"), "// non-dep file\n").unwrap();

            for &idx in order {
                let (rel_path, content) = fragments[idx];
                let full_path = dep_dir.join(rel_path);
                if let Some(parent) = full_path.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(&full_path, content).unwrap();
            }

            let inputs_path = tmp.path().join("aidl_sources");
            fs::write(&inputs_path, format!("{}\n", aidl_file.display())).unwrap();

            run(AidlWrapperArgs {
                aidl_path: PathBuf::from("true"),
                base: vec![base],
                include_base: vec![],
                dependency_dir: dep_dir.clone(),
                deps: vec![],
                args: vec![],
                inputs_path,
                version: None,
            })
            .unwrap();

            for (rel_path, _) in &fragments {
                assert!(!dep_dir.join(rel_path).exists(), "{rel_path} should be removed");
            }
            assert!(dep_dir.join("keep.rs").exists(), "non-.d files should be preserved");

            fs::read_to_string(dep_dir.join(DEPS_FILE)).unwrap()
        };

        let expected = [
            "alpha.rs : \\",
            "  Alpha.aidl",
            "zeta.rs : \\",
            "  Zeta.aidl",
            "a/only.cpp : \\",
            "  a/Only.aidl",
            "a/sub/deep.cpp : \\",
            "  a/sub/Deep.aidl",
            "b/first.cpp : \\",
            "  b/First.aidl",
            "b/second.cpp : \\",
            "  b/Second.aidl",
        ]
        .join("\n");

        let forward = run_with_order(&[0, 1, 2, 3, 4, 5]);
        let reverse = run_with_order(&[5, 4, 3, 2, 1, 0]);
        let interleaved = run_with_order(&[4, 1, 5, 0, 3, 2]);

        assert_eq!(forward, expected);
        assert_eq!(reverse, expected);
        assert_eq!(interleaved, expected);
    }
}
