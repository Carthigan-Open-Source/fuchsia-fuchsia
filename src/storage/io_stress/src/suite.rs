// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Result;
use argh::FromArgs;
use io_stress::stress::{self, MemoryPressureStats, watch_memory_pressure};
use io_stress::workloads::{
    MB, RandomArgs, SequentialArgs, TransferArgs, WorkloadSpec, WorkloadSubcommand,
    compute_streaming_file_size, query_data_free_bytes, run_workloads,
};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

#[derive(FromArgs, Debug)]
/// Dynamic Storage IO Stress Suite Runner
struct SuiteArgs {
    /// duration of each workload run in seconds (default: 10)
    #[argh(option, default = "10")]
    duration_secs: u64,

    /// evaluation track to run: "fairness", "correctness", "stress", "streaming", or "all"
    /// ("all" excludes "streaming"; default: "all")
    #[argh(option, default = "String::from(\"all\")")]
    track: String,

    /// output path for fuchsiaperf json results
    #[argh(option)]
    output_fuchsiaperf: Option<String>,

    /// optional output path for 1 Hz per-worker time-series CSV
    #[argh(option)]
    timeseries_csv: Option<String>,
}

#[fuchsia::main(logging_tags = ["io_stress_suite"])]
async fn main(args: SuiteArgs) -> Result<()> {
    if let Ok(entries) = std::fs::read_dir("/data") {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.starts_with("stress_target_"))
                .unwrap_or(false)
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    let mem_stats = Arc::new(MemoryPressureStats::new());

    let mem_stats_clone = mem_stats.clone();
    let _watcher_task = fuchsia_async::Task::spawn(async move {
        if let Err(e) = watch_memory_pressure(mem_stats_clone).await {
            log::error!("Memory pressure watcher task failed: {:?}", e);
        }
    });

    run_orchestrated_suite(
        args.duration_secs,
        &args.track,
        args.output_fuchsiaperf.as_deref(),
        args.timeseries_csv.as_deref().map(Path::new),
        mem_stats,
    )
    .await?;

    Ok(())
}

async fn run_orchestrated_suite(
    duration_secs: u64,
    track: &str,
    output_fuchsiaperf: Option<&str>,
    timeseries_csv: Option<&Path>,
    mem_stats: Arc<MemoryPressureStats>,
) -> Result<()> {
    let num_cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let cpu_load_cores = std::cmp::max(1, num_cpus - 1);

    let run_fairness = track.eq_ignore_ascii_case("all") || track.eq_ignore_ascii_case("fairness");
    let run_correctness =
        track.eq_ignore_ascii_case("all") || track.eq_ignore_ascii_case("correctness");
    let run_stress = track.eq_ignore_ascii_case("all") || track.eq_ignore_ascii_case("stress");
    let run_streaming = track.eq_ignore_ascii_case("streaming");

    let mut all_perf_results = Vec::new();

    // Track 1: Fairness
    if run_fairness {
        println!("=========================================================================");
        println!("TRACK 1: Fairness");
        println!("=========================================================================");

        println!("------------------------------------------------------------------------");
        println!("Run 1.1: Fairness (Light) - Throttled (2x Database + 1x Download)");
        println!("------------------------------------------------------------------------");
        let run_1_1_subs = make_fairness_light(15, 1);
        all_perf_results.extend(
            run_workloads(
                "fairness_light",
                run_1_1_subs,
                duration_secs,
                mem_stats.clone(),
                timeseries_csv,
            )
            .await?,
        );
        stress::wait_for_cooldown(&mem_stats, Duration::from_secs(60)).await?;

        println!("------------------------------------------------------------------------");
        println!(
            "Run 1.2: Fairness (Heavy) - Throttled (4x Database + Download + Media + Compress + Copy)"
        );
        println!("------------------------------------------------------------------------");
        let run_1_2_subs = make_fairness_heavy(15, 1);
        all_perf_results.extend(
            run_workloads(
                "fairness_heavy",
                run_1_2_subs,
                duration_secs,
                mem_stats.clone(),
                timeseries_csv,
            )
            .await?,
        );
        stress::wait_for_cooldown(&mem_stats, Duration::from_secs(60)).await?;
    }

    // Track 2: Correctness
    if run_correctness {
        println!("=========================================================================");
        println!("TRACK 2: Correctness");
        println!("=========================================================================");

        println!("------------------------------------------------------------------------");
        println!("Run 2.1: Correctness (Light) - Unconstrained (AppLaunch + Copy + 2x Database)");
        println!("------------------------------------------------------------------------");
        let run_2_1_subs = make_correctness_light();
        all_perf_results.extend(
            run_workloads(
                "correctness_light",
                run_2_1_subs,
                duration_secs,
                mem_stats.clone(),
                timeseries_csv,
            )
            .await?,
        );
        stress::wait_for_cooldown(&mem_stats, Duration::from_secs(60)).await?;

        println!("------------------------------------------------------------------------");
        println!(
            "Run 2.2: Correctness (Heavy) - Unconstrained (2x AppLaunch + 2x Copy + 2x Compress + 2x Database)"
        );
        println!("------------------------------------------------------------------------");
        let run_2_2_subs = make_correctness_heavy();
        all_perf_results.extend(
            run_workloads(
                "correctness_heavy",
                run_2_2_subs,
                duration_secs,
                mem_stats.clone(),
                timeseries_csv,
            )
            .await?,
        );
        stress::wait_for_cooldown(&mem_stats, Duration::from_secs(60)).await?;
    }

    // Track 3: Stress
    if run_stress {
        println!("=========================================================================");
        println!("TRACK 3: Stress");
        println!("=========================================================================");

        println!("------------------------------------------------------------------------");
        println!("Run 3.1: Stress (Light) - CPU Loaded (Fairness Light Workload)");
        println!("------------------------------------------------------------------------");
        {
            let _cpu_stressor = stress::CpuStressor::start(cpu_load_cores);
            let run_3_1_subs = make_fairness_light(15, 1);
            all_perf_results.extend(
                run_workloads(
                    "stress_light",
                    run_3_1_subs,
                    duration_secs,
                    mem_stats.clone(),
                    timeseries_csv,
                )
                .await?,
            );
        }
        stress::wait_for_cooldown(&mem_stats, Duration::from_secs(60)).await?;

        println!("------------------------------------------------------------------------");
        println!(
            "Run 3.2: Stress (Heavy) - CPU + Memory Pressure Loaded (Fairness Heavy Workload)"
        );
        println!("------------------------------------------------------------------------");
        {
            let _cpu_stressor = stress::CpuStressor::start(cpu_load_cores);
            let _mem_stressor =
                stress::MemoryPressureGuard::new(fidl_fuchsia_memorypressure::Level::Warning)?;
            let run_3_2_subs = make_fairness_heavy(15, 1);
            all_perf_results.extend(
                run_workloads(
                    "stress_heavy",
                    run_3_2_subs,
                    duration_secs,
                    mem_stats.clone(),
                    timeseries_csv,
                )
                .await?,
            );
        }
        stress::wait_for_cooldown(&mem_stats, Duration::from_secs(60)).await?;
    }

    // Track 4: Streaming (opt-in; excluded from "all" to keep CI perf metric names unchanged)
    if run_streaming {
        println!("=========================================================================");
        println!("TRACK 4: Streaming");
        println!("=========================================================================");

        println!("------------------------------------------------------------------------");
        println!("Run 4.1: Streaming (Max) - Unthrottled Sequential Writer");
        println!("------------------------------------------------------------------------");
        let run_4_1_subs = make_streaming_max()?;
        all_perf_results.extend(
            run_workloads(
                "streaming_max",
                run_4_1_subs,
                duration_secs,
                mem_stats.clone(),
                timeseries_csv,
            )
            .await?,
        );
        stress::wait_for_cooldown(&mem_stats, Duration::from_secs(60)).await?;

        println!("------------------------------------------------------------------------");
        println!(
            "Run 4.2: Streaming (Contended) - Unthrottled Sequential Writer + Random Fsync + Random Reader"
        );
        println!("------------------------------------------------------------------------");
        let run_4_2_subs = make_streaming_contended()?;
        all_perf_results.extend(
            run_workloads(
                "streaming_contended",
                run_4_2_subs,
                duration_secs,
                mem_stats.clone(),
                timeseries_csv,
            )
            .await?,
        );
        stress::wait_for_cooldown(&mem_stats, Duration::from_secs(60)).await?;

        println!("------------------------------------------------------------------------");
        println!("Run 4.3: Streaming (Paced) - Unthrottled Sequential Writer + Paced 4 MiB Writer");
        println!("------------------------------------------------------------------------");
        let run_4_3_subs = make_streaming_paced()?;
        all_perf_results.extend(
            run_workloads(
                "streaming_paced",
                run_4_3_subs,
                duration_secs,
                mem_stats.clone(),
                timeseries_csv,
            )
            .await?,
        );
        stress::wait_for_cooldown(&mem_stats, Duration::from_secs(60)).await?;
    }

    if let Some(out_path) = output_fuchsiaperf {
        let json_str = serde_json::to_string_pretty(&all_perf_results)?;
        std::fs::write(out_path, json_str)?;
        println!("Wrote FuchsiaPerf JSON export to: {}", out_path);
    }

    println!("=========================================================================");
    println!("All selected tracks completed successfully.");
    println!("=========================================================================");
    Ok(())
}

fn get_file_sizes() -> (u64, u64) {
    let total_physmem = zx::system_get_physmem();
    if total_physmem <= 4_500_000_000 {
        (268_435_456, 16_777_216)
    } else {
        (1_073_741_824, 67_108_864)
    }
}

fn db_worker(size: u64, rate: u64, read_pct: u32) -> WorkloadSpec {
    WorkloadSpec::new(
        "Database",
        WorkloadSubcommand::Random(RandomArgs {
            op_size_bytes: 4096,
            file_size_bytes: size,
            read_percentage: read_pct,
            fsync_every_n_ops: 16,
            rate_mibs: rate,
            seed: 0,
        }),
    )
}

const DOWNLOAD_OP_SIZE: u64 = 131_072;
const PACED_WRITER_OP_SIZE: u64 = 4 * MB;
const PACED_WRITER_RATE_MIBS: u64 = 16;

fn download_worker(size: u64, rate: u64) -> WorkloadSpec {
    WorkloadSpec::new(
        "Download",
        WorkloadSubcommand::Sequential(SequentialArgs {
            op_size_bytes: DOWNLOAD_OP_SIZE,
            file_size_bytes: size,
            rate_mibs: rate,
            fsync_every_n_ops: 0,
            read: false,
        }),
    )
}

fn paced_writer(size: u64) -> WorkloadSpec {
    WorkloadSpec::new(
        "PacedWriter",
        WorkloadSubcommand::Sequential(SequentialArgs {
            op_size_bytes: PACED_WRITER_OP_SIZE,
            file_size_bytes: size,
            rate_mibs: PACED_WRITER_RATE_MIBS,
            fsync_every_n_ops: 0,
            read: false,
        }),
    )
}

fn media_worker(size: u64, rate: u64) -> WorkloadSpec {
    WorkloadSpec::new(
        "Media",
        WorkloadSubcommand::Sequential(SequentialArgs {
            op_size_bytes: 131072,
            file_size_bytes: size,
            rate_mibs: rate,
            fsync_every_n_ops: 512,
            read: false,
        }),
    )
}

fn copy_worker(size: u64, rate: u64) -> WorkloadSpec {
    WorkloadSpec::new(
        "Copy",
        WorkloadSubcommand::Transfer(TransferArgs {
            op_size_bytes: 131072,
            file_size_bytes: size,
            xor_transform: false,
            fsync_every_n_ops: 0,
            rate_mibs: rate,
        }),
    )
}

fn compress_worker(size: u64, rate: u64) -> WorkloadSpec {
    WorkloadSpec::new(
        "Compress",
        WorkloadSubcommand::Transfer(TransferArgs {
            op_size_bytes: 131072,
            file_size_bytes: size,
            xor_transform: true,
            fsync_every_n_ops: 0,
            rate_mibs: rate,
        }),
    )
}

fn app_launch_worker(size: u64) -> WorkloadSpec {
    WorkloadSpec::new(
        "AppLaunch",
        WorkloadSubcommand::Random(RandomArgs {
            op_size_bytes: 4096,
            file_size_bytes: size,
            read_percentage: 50,
            fsync_every_n_ops: 0,
            rate_mibs: 0,
            seed: 0,
        }),
    )
}

fn make_fairness_light(seq_rate: u64, rand_rate: u64) -> Vec<WorkloadSpec> {
    let (seq_size, rand_size) = get_file_sizes();
    vec![
        download_worker(seq_size, seq_rate),
        db_worker(rand_size, rand_rate, 0),
        db_worker(rand_size, rand_rate, 100),
    ]
}

fn make_fairness_heavy(seq_rate: u64, rand_rate: u64) -> Vec<WorkloadSpec> {
    let (seq_size, rand_size) = get_file_sizes();
    vec![
        db_worker(rand_size, rand_rate, 0),
        db_worker(rand_size, rand_rate, 0),
        db_worker(rand_size, rand_rate, 100),
        db_worker(rand_size, rand_rate, 100),
        download_worker(seq_size, seq_rate),
        media_worker(seq_size, seq_rate),
        compress_worker(seq_size, 10),
        copy_worker(seq_size, 10),
    ]
}

fn make_correctness_light() -> Vec<WorkloadSpec> {
    let (seq_size, rand_size) = get_file_sizes();
    vec![
        app_launch_worker(rand_size),
        copy_worker(seq_size, 0),
        db_worker(rand_size, 1, 0),
        db_worker(rand_size, 1, 100),
    ]
}

fn make_correctness_heavy() -> Vec<WorkloadSpec> {
    let (seq_size, rand_size) = get_file_sizes();
    vec![
        app_launch_worker(rand_size),
        app_launch_worker(rand_size),
        copy_worker(seq_size, 0),
        copy_worker(seq_size, 0),
        compress_worker(seq_size, 0),
        compress_worker(seq_size, 0),
        db_worker(rand_size, 1, 0),
        db_worker(rand_size, 1, 100),
    ]
}

fn get_streaming_file_size() -> Result<u64> {
    let (default_seq, _) = get_file_sizes();
    match query_data_free_bytes() {
        Ok(free) => {
            let computed = compute_streaming_file_size(zx::system_get_physmem(), free);
            if computed >= DOWNLOAD_OP_SIZE {
                Ok(computed)
            } else {
                anyhow::bail!(
                    "Free /data space ({} B) too small for streaming workload (computed {} B < {} B op size)",
                    free,
                    computed,
                    DOWNLOAD_OP_SIZE
                );
            }
        }
        Err(e) => {
            log::warn!(
                "Failed to query /data free space ({:#}); falling back to default streaming size {} B",
                e,
                default_seq
            );
            Ok(default_seq)
        }
    }
}

fn make_streaming_max() -> Result<Vec<WorkloadSpec>> {
    let stream_size = get_streaming_file_size()?;
    Ok(vec![download_worker(stream_size, 0)])
}

fn make_streaming_contended() -> Result<Vec<WorkloadSpec>> {
    let (_, rand_size) = get_file_sizes();
    let stream_size = get_streaming_file_size()?;
    Ok(vec![
        download_worker(stream_size, 0),
        db_worker(rand_size, 1, 0),
        db_worker(rand_size, 1, 100),
    ])
}

fn make_streaming_paced() -> Result<Vec<WorkloadSpec>> {
    let (default_seq, _) = get_file_sizes();
    let stream_size = get_streaming_file_size()?;
    let paced_size = std::cmp::min(default_seq, (stream_size / 4) & !(PACED_WRITER_OP_SIZE - 1));
    if paced_size < PACED_WRITER_OP_SIZE {
        anyhow::bail!(
            "Streaming budget ({} B) too small for paced writer ({} B op size)",
            stream_size,
            PACED_WRITER_OP_SIZE
        );
    }
    let bulk_size = stream_size.saturating_sub(paced_size);
    Ok(vec![download_worker(bulk_size, 0), paced_writer(paced_size)])
}
