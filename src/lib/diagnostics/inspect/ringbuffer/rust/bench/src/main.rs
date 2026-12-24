// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Microbenchmarks for `inspect_ringbuffer`.
//!
//! TODO(https://fxbug.dev/598231354): Add benchmarks for `RingBuffer::append` (including eviction
//! and wrap-around paths) and `RingBufferReader::iter` (contiguous, wrapped, and mixed record
//! sizes) once those implementations land.

#![forbid(unsafe_code)]

mod varint;

use fuchsia_criterion::FuchsiaCriterion;
use fuchsia_criterion::criterion::Criterion;
use std::mem;
use std::time::Duration;

fn main() {
    let mut c = FuchsiaCriterion::default();
    let internal_c: &mut Criterion = &mut c;
    *internal_c = mem::take(internal_c)
        .warm_up_time(Duration::from_millis(10))
        .measurement_time(Duration::from_millis(100))
        // Reduce sample size from Criterion's default of 100 so suggested warm-up and measurement
        // times are respected on infra bots.
        .sample_size(20);

    let mut group = c.benchmark_group("fuchsia.rust_inspect.ringbuffer_benchmarks");
    varint::bench(&mut group);
    group.finish();
}
