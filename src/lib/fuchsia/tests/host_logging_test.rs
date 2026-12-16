// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Checks that, on host, the logs of a test carry the tags of that test whichever of the test's
//! threads they come from, even though all the tests of a binary run in one process.
//!
//! The logs go to stderr, so the tests at the end of this file run this binary again, with only
//! some of the tests before them selected, and look at what that writes.

use log::{debug, info};
use std::collections::HashMap;
use std::process::Command;
use std::sync::Barrier;

/// Set in the environment of the process that runs the `child_*` and `repeated_*` tests.
const CHILD_ENV: &str = "FUCHSIA_HOST_LOGGING_TEST_CHILD";

/// The number of tasks that each run of a `child_*` or `repeated_*` test spawns.
const TASKS: usize = 32;

/// The number of times that the `repeated_*` test is run, all at the same time.
const REPEATS: usize = 4;

fn is_child() -> bool {
    std::env::var_os(CHILD_ENV).is_some()
}

/// Logs from the calling task, from spawned tasks, and from a thread that runs blocking work.
async fn log_from_executor(name: &'static str) {
    info!("{name} main");
    let tasks: Vec<_> = (0..TASKS)
        .map(|_| fuchsia_async::Task::spawn(async move { info!("{name} task") }))
        .collect();
    for task in tasks {
        task.await;
    }
    fuchsia_async::unblock(move || info!("{name} unblock")).await;
}

/// Logs from a thread that was not created by the test's executor.
fn log_from_unrelated_thread(name: &'static str) {
    std::thread::spawn(move || info!("{name} unrelated")).join().unwrap();
}

#[fuchsia::test(threads = 4, logging_tags = ["alpha"])]
async fn child_multithreaded_alpha() {
    if is_child() {
        log_from_executor("alpha").await;
        log_from_unrelated_thread("alpha");
    }
}

#[fuchsia::test(threads = 4, logging_tags = ["beta"])]
async fn child_multithreaded_beta() {
    if is_child() {
        log_from_executor("beta").await;
        log_from_unrelated_thread("beta");
    }
}

#[fuchsia::test(logging_tags = ["gamma"])]
async fn child_singlethreaded_gamma() {
    if is_child() {
        log_from_executor("gamma").await;
        log_from_unrelated_thread("gamma");
    }
}

#[fuchsia::test(logging_tags = ["delta"])]
fn child_not_async_delta() {
    if is_child() {
        // This test creates its executor itself.
        fuchsia_async::SendExecutorBuilder::new()
            .num_threads(2)
            .build()
            .run(log_from_executor("delta"));
        log_from_unrelated_thread("delta");
    }
}

#[fuchsia::test]
fn child_without_logging() {
    if is_child() {
        info!("epsilon main");
    }
}

/// This test asks for more verbose logs than the tests before it.
#[fuchsia::test(logging_tags = ["eta"], logging_minimum_severity = "debug")]
fn child_verbose_eta() {
    if is_child() {
        debug!("eta main");
    }
}

/// The test runner can run an async test several times and have several of the runs going at
/// once, each on a thread of its own. See `run_children` for how it is told to.
#[fuchsia::test(logging_tags = ["zeta"])]
async fn repeated_zeta() {
    // Every run waits here for all the others. A thread has one run going at a time, so this
    // puts each run on a different thread: the test's own and the ones started for the other
    // runs.
    static ALL_RUNNING: Barrier = Barrier::new(REPEATS);
    if is_child() {
        ALL_RUNNING.wait();
        log_from_executor("zeta").await;
    }
}

/// Runs the tests whose names contain `filter` in a new process, `test_threads` at a time, and
/// returns the tags that each message was logged with, keyed by message. The async tests are run
/// `repeats` times each, with all the runs of a test going at once.
fn run_children(filter: &str, test_threads: usize, repeats: usize) -> HashMap<String, Vec<String>> {
    let output = Command::new(std::env::current_exe().unwrap())
        .arg(filter)
        .arg(format!("--test-threads={test_threads}"))
        .env(CHILD_ENV, "1")
        // These tell `fuchsia_async::test_support` how many times to run an async test, how many
        // of the runs to have going at once, and not to limit the number of threads. They are
        // always set so that what is in the environment of this process, which the new process
        // inherits, does not change how many times the messages are logged.
        .env("FASYNC_TEST_REPEAT_COUNT", repeats.to_string())
        .env("FASYNC_TEST_MAX_CONCURRENCY", repeats.to_string())
        .env("FASYNC_TEST_MAX_THREADS", "0")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");

    let mut tags_by_message = HashMap::<String, Vec<String>>::new();
    for line in stderr.lines() {
        // A line is "<time> <severity> [<tags>] <message>", or "<time> <severity> <message>"
        // without tags.
        let severities = [" INFO ", " DEBUG "];
        let Some((_, rest)) = severities.iter().find_map(|s| line.split_once(*s)) else { continue };
        let (tags, message) = match rest.strip_prefix('[').and_then(|rest| rest.split_once("] ")) {
            Some((tags, message)) => (tags, message),
            None => ("", rest),
        };
        tags_by_message.entry(message.to_string()).or_default().push(tags.to_string());
    }
    tags_by_message
}

#[test]
fn logs_carry_the_tags_of_their_test() {
    if is_child() {
        return;
    }
    // Run the tests at the same time and then one after another.
    for test_threads in [8, 1] {
        let tags_by_message = run_children("child_", test_threads, 1);
        let tags = |message: String| tags_by_message.get(&message).cloned().unwrap_or_default();
        for (name, test_tags) in [
            ("alpha", "child_multithreaded_alpha, alpha"),
            ("beta", "child_multithreaded_beta, beta"),
            ("gamma", "child_singlethreaded_gamma, gamma"),
            ("delta", "child_not_async_delta, delta"),
        ] {
            assert_eq!(tags(format!("{name} main")), [test_tags], "{name}");
            assert_eq!(tags(format!("{name} task")), vec![test_tags; TASKS], "{name}");
            assert_eq!(tags(format!("{name} unblock")), [test_tags], "{name}");
            // A thread that the test's executor did not create logs without tags.
            assert_eq!(tags(format!("{name} unrelated")), [""], "{name}");
        }
        // A test that does not enable logging has no tags to log with.
        assert!(tags("epsilon main".to_string()).iter().all(String::is_empty));
        // The minimum severity is that of the process. A test that asks for more verbose logs
        // gets them even when another test, which did not, initialized logging first.
        assert_eq!(tags("eta main".to_string()), ["child_verbose_eta, eta"]);
    }
}

#[test]
fn concurrent_runs_carry_the_tags_of_their_test() {
    if is_child() {
        return;
    }
    let tags_by_message = run_children("repeated_", 1, REPEATS);
    let tags = |message: &str| tags_by_message.get(message).cloned().unwrap_or_default();
    // All but one of the runs are on threads that were started to run the test again, and log
    // from there, from the tasks of the executor created there and from its `unblock` thread.
    let test_tags = "repeated_zeta, zeta";
    assert_eq!(tags("zeta main"), vec![test_tags; REPEATS]);
    assert_eq!(tags("zeta task"), vec![test_tags; REPEATS * TASKS]);
    assert_eq!(tags("zeta unblock"), vec![test_tags; REPEATS]);
}
