// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::environment::get_user_config;
use crate::types::{DoctorRecorderParameters, DoctorStepHandler, StepResult, StepType};
use anyhow::{Context, Result, anyhow};
use ffx_config::EnvironmentContext;
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime};

const PLATFORM_INFO_FILENAME: &str = "platform.json";
const USER_CONFIG_FILENAME: &str = "user_config.txt";

pub fn get_kernel_name() -> Result<String> {
    Ok(String::from_utf8(Command::new("uname").output()?.stdout)?)
}

pub fn get_platform_info() -> Result<String> {
    let kernel_name = match get_kernel_name() {
        Ok(s) => s,
        Err(e) => format!("Could not get kernel name: {}", e),
    };

    let platform_info = json!({
        "kernel_name": kernel_name.trim(),
    });

    Ok(serde_json::to_string_pretty(&platform_info)?)
}

pub async fn doctor_record(
    ctx: &EnvironmentContext,
    step_handler: &mut impl DoctorStepHandler,
    record_params: DoctorRecorderParameters,
) -> Result<()> {
    let log_root = record_params
        .log_root
        .clone()
        .context("log_root not present despite record set to true")?;
    let output_dir = record_params
        .output_dir
        .clone()
        .context("output_dir not present despite record set to true")?;

    let log_files: Vec<PathBuf> = collect_log_files(log_root.clone())?;

    step_handler.step(StepType::GeneratingRecord).await?;

    let platform_info = match get_platform_info() {
        Ok(s) => s,
        Err(e) => format!("Could not serialize platform info: {}", e),
    };

    let final_path = {
        let mut r = record_params.recorder.lock().await;
        r.add_sources(log_files);
        r.add_content(PLATFORM_INFO_FILENAME, platform_info);

        if record_params.user_config_enabled {
            let config_str = match get_user_config(ctx) {
                Ok(s) => s,
                Err(e) => format!("Could not get config data output: {}", e),
            };
            r.add_content(USER_CONFIG_FILENAME, config_str);
        }

        match r.generate(output_dir.clone()) {
            Ok(p) => p,
            Err(e) => {
                let path = &output_dir.to_str().unwrap_or("path undefined");
                let advice = "You can change the output directory for the generated zip file \
                                  using `--output-dir`.";
                let default_err_msg =
                    Err(anyhow!("{}\nCould not write to: {}\n{}", e, path, advice));

                match &e {
                    doctor_utils::DoctorUtilsError::Zip(zip::result::ZipError::Io(io_error)) => {
                        match io_error.raw_os_error() {
                            Some(27) => Err(anyhow!(
                                "{}\nMake sure you can write files larger than 1MB to: {}\n{}",
                                e,
                                path,
                                advice
                            ))?,
                            _ => default_err_msg?,
                        }
                    }
                    _ => default_err_msg?,
                }
            }
        }
    };

    step_handler.result(StepResult::Success).await?;
    step_handler.output_step(StepType::RecordGenerated(final_path.canonicalize()?)).await?;
    Ok(())
}

pub fn collect_log_files(root_dir: PathBuf) -> Result<Vec<PathBuf>> {
    let now = SystemTime::now();
    // Get all log files that have been modified recently.
    const NINETY_DAYS_SECS: u64 = 60 * 60 * 24 * 90;
    const MAX_AGE: Duration = Duration::from_secs(NINETY_DAYS_SECS);

    let list = root_dir
        .read_dir()?
        .filter_map(|entry| {
            if let Ok(d) = entry {
                Some(d.path())
            } else {
                log::debug!("Skipping read dir was an error: {entry:?}");
                None
            }
        })
        .filter(|p| {
            let ext = p.extension().unwrap_or_default();
            if ext == "log" || ext == "serial" {
                true
            } else {
                log::debug!("Skipping non .log/.serial extension {:?}", p);
                false
            }
        })
        .filter_map(|p| match fs::symlink_metadata(&p) {
            Ok(mdata) if mdata.is_file() => Some((p, mdata)),
            Ok(mdata) => {
                log::debug!("Skipping non-regular file {:?} ({:?})", p, mdata.file_type());
                None
            }
            Err(e) => {
                log::error!("could not read metadata for {:?}: {e}", p);
                None
            }
        })
        .filter_map(|(p, mdata)| match mdata.modified() {
            Ok(mdate) => Some((p, mdate)),
            Err(e) => {
                log::error!("could not read modified time for {:?}: {e}", p);
                None
            }
        })
        .filter_map(|(p, mdate)| match now.duration_since(mdate) {
            Ok(age) => {
                if age < MAX_AGE {
                    Some(p)
                } else {
                    log::debug!("Skipping {p:?} too  old {}", age.as_secs());
                    None
                }
            }
            Err(e) => {
                log::error!("could not determine duration {p:?}: {e}");
                None
            }
        })
        .collect();
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    #[fuchsia::test]
    async fn test_collect_log_files() -> Result<()> {
        let temp_dir = tempdir()?;
        let temp_path = temp_dir.path();

        let log_file = temp_path.join("ffx.log");
        let serial_file = temp_path.join("emulator.log.serial");
        let other_file = temp_path.join("test.txt");

        File::create(&log_file)?;
        File::create(&serial_file)?;
        File::create(&other_file)?;

        let collected = collect_log_files(temp_path.to_path_buf())?;
        assert_eq!(collected.len(), 2);
        assert!(collected.contains(&log_file));
        assert!(collected.contains(&serial_file));
        assert!(!collected.contains(&other_file));

        Ok(())
    }

    #[cfg(unix)]
    #[fuchsia::test]
    async fn test_collect_log_files_skips_symlinks() -> Result<()> {
        let temp_dir = tempdir()?;
        let log_dir = temp_dir.path().join("logs");
        fs::create_dir(&log_dir)?;

        let regular_log = log_dir.join("ffx.log");
        let regular_serial = log_dir.join("emulator.log.serial");
        File::create(&regular_log)?;
        File::create(&regular_serial)?;

        let sensitive_target = temp_dir.path().join("sensitive.txt");
        fs::write(&sensitive_target, "secret")?;
        let target_dir = temp_dir.path().join("target_dir");
        fs::create_dir(&target_dir)?;
        let plain_dir_log = log_dir.join("plain_dir.log");
        fs::create_dir(&plain_dir_log)?;

        let symlink_log = log_dir.join("symlink.log");
        let symlink_serial = log_dir.join("symlink.serial");
        let broken_symlink_log = log_dir.join("broken.log");
        let symlink_dir_log = log_dir.join("dir_link.log");

        symlink(&sensitive_target, &symlink_log)?;
        symlink(&sensitive_target, &symlink_serial)?;
        symlink(temp_dir.path().join("nonexistent.txt"), &broken_symlink_log)?;
        symlink(&target_dir, &symlink_dir_log)?;

        let collected = collect_log_files(log_dir)?;
        assert_eq!(collected.len(), 2);
        assert!(collected.contains(&regular_log));
        assert!(collected.contains(&regular_serial));
        assert!(!collected.contains(&symlink_log));
        assert!(!collected.contains(&symlink_serial));
        assert!(!collected.contains(&broken_symlink_log));
        assert!(!collected.contains(&symlink_dir_log));
        assert!(!collected.contains(&plain_dir_log));

        Ok(())
    }
}
