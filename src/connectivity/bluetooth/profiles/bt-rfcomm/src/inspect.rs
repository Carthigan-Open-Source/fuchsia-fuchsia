// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fuchsia Inspect backend for the RFCOMM [`Diagnostics`] trait.
// TODO(https://fxbug.dev/594839655): Move the Fuchsia Inspect backend into a shared crate.

use fuchsia_async as fasync;
use fuchsia_bluetooth::inspect::DataStreamInspect;
use fuchsia_inspect as inspect;
use fuchsia_inspect_derive::WithInspect;
use windowed_stats::experimental::inspect::{InspectSender, InspectedTimeMatrix, TimeMatrixClient};
use windowed_stats::experimental::series::interpolation::ConstantSample;
use windowed_stats::experimental::series::statistic::Sum;
use windowed_stats::experimental::series::{SamplingProfile, TimeMatrix};

use crate::rfcomm::diagnostics::{self, DataStream, Diagnostics};

impl Diagnostics for inspect::Node {
    type Uint = inspect::UintProperty;
    type Str = inspect::StringProperty;
    type DataStream = FuchsiaDataStream;

    fn create_child(&self, name: &str) -> Self {
        inspect::Node::create_child(self, name)
    }

    fn create_uint(&self, name: &str, value: u64) -> Self::Uint {
        inspect::Node::create_uint(self, name, value)
    }

    fn create_string(&self, name: &str, value: &str) -> Self::Str {
        inspect::Node::create_string(self, name, value)
    }

    fn record_uint(&self, name: &str, value: u64) {
        inspect::Node::record_uint(self, name, value)
    }

    fn record_string(&self, name: &str, value: &str) {
        inspect::Node::record_string(self, name, value)
    }

    fn create_data_stream(&self, name: &str) -> Self::DataStream {
        FuchsiaDataStream::new(self, name)
    }

    fn unique_name(prefix: &str) -> String {
        inspect::unique_name(prefix)
    }
}

impl diagnostics::UintProperty for inspect::UintProperty {
    fn set(&self, value: u64) {
        inspect::Property::set(self, value)
    }
}

impl diagnostics::StringProperty for inspect::StringProperty {
    fn set(&self, value: &str) {
        inspect::Property::set(self, value)
    }
}

/// A started data stream with a `timeseries_bytes` time matrix recorded under its node.
pub struct FuchsiaDataStream {
    stream: DataStreamInspect,
    time_series: InspectedTimeMatrix<u64>,
}

impl FuchsiaDataStream {
    fn new(parent: &inspect::Node, name: &str) -> Self {
        let mut stream =
            DataStreamInspect::default().with_inspect(parent, name).unwrap_or_default();
        // A balanced sampling profile optimizes for bursty traffic resolution and memory
        // efficiency over extended durations.
        let matrix = TimeMatrix::<Sum<u64>, ConstantSample>::new(
            SamplingProfile::balanced(),
            ConstantSample::new(0u64),
        );
        let time_series = TimeMatrixClient::new(stream.node().clone_weak())
            .inspect_time_matrix("timeseries_bytes", matrix);
        stream.start();
        Self { stream, time_series }
    }

    #[cfg(test)]
    fn set_time_series_for_test(&mut self, time_series: InspectedTimeMatrix<u64>) {
        self.time_series = time_series;
    }
}

impl std::fmt::Debug for FuchsiaDataStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FuchsiaDataStream").finish_non_exhaustive()
    }
}

impl DataStream for FuchsiaDataStream {
    fn record_transferred(&mut self, bytes: usize) {
        self.stream.record_transferred(bytes, fasync::MonotonicInstant::now());
        self.time_series.fold_or_log_error(bytes as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;
    use diagnostics_assertions::assert_data_tree;
    use fuchsia_async::DurationExt;
    use windowed_stats::experimental::testing::{MockTimeMatrixClient, TimeMatrixCall};

    #[fuchsia::test]
    fn duplex_data_stream_inspect_tree_updates_when_changed() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_234_567));

        let inspect = inspect::Inspector::default();
        let mut inbound = inspect.root().create_data_stream("inbound_stream");
        let mut outbound = inspect.root().create_data_stream("outbound_stream");
        // Streams start on creation. Both nodes should have same start_time.
        assert_data_tree!(@executor exec, inspect, root: {
            inbound_stream: {
                bytes_per_second_current: 0u64,
                start_time: 1_234_567i64,
                streaming_secs: 0u64,
                total_bytes: 0u64,
                timeseries_bytes: contains {},
            },
            outbound_stream: {
                bytes_per_second_current: 0u64,
                start_time: 1_234_567i64,
                streaming_secs: 0u64,
                total_bytes: 0u64,
                timeseries_bytes: contains {},
            },
        });

        exec.set_fake_time(zx::MonotonicDuration::from_seconds(1).after_now());
        // An inbound transfer should have no impact on the outbound stats.
        inbound.record_transferred(500);
        assert_data_tree!(@executor exec, inspect, root: {
            inbound_stream: {
                bytes_per_second_current: 500u64,
                start_time: 1_234_567i64,
                streaming_secs: 1u64,
                total_bytes: 500u64,
                timeseries_bytes: contains {},
            },
            outbound_stream: {
                bytes_per_second_current: 0u64,
                start_time: 1_234_567i64,
                streaming_secs: 0u64,
                total_bytes: 0u64,
                timeseries_bytes: contains {},
            },
        });

        exec.set_fake_time(zx::MonotonicDuration::from_seconds(1).after_now());
        outbound.record_transferred(250);
        assert_data_tree!(@executor exec, inspect, root: {
            inbound_stream: {
                bytes_per_second_current: 500u64, // 500 bytes in 1 second
                start_time: 1_234_567i64,
                streaming_secs: 1u64,
                total_bytes: 500u64,
                timeseries_bytes: contains {},
            },
            outbound_stream: {
                bytes_per_second_current: 125u64, // 250 bytes in 2 seconds
                start_time: 1_234_567i64,
                streaming_secs: 2u64,
                total_bytes: 250u64,
                timeseries_bytes: contains {},
            },
        });
    }

    #[fuchsia::test]
    fn time_series_recording() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000));
        let inspect = inspect::Inspector::default();

        let mut inbound = inspect.root().create_data_stream("inbound_stream");
        let mut outbound = inspect.root().create_data_stream("outbound_stream");

        let mock_client = MockTimeMatrixClient::new();

        let rx_matrix = TimeMatrix::<Sum<u64>, ConstantSample>::new(
            SamplingProfile::balanced(),
            ConstantSample::new(0u64),
        );
        let tx_matrix = TimeMatrix::<Sum<u64>, ConstantSample>::new(
            SamplingProfile::balanced(),
            ConstantSample::new(0u64),
        );

        let mock_rx = mock_client.inspect_time_matrix("rx_test_bytes", rx_matrix);
        let mock_tx = mock_client.inspect_time_matrix("tx_test_bytes", tx_matrix);
        inbound.set_time_series_for_test(mock_rx);
        outbound.set_time_series_for_test(mock_tx);

        inbound.record_transferred(500);
        exec.set_fake_time(zx::MonotonicDuration::from_seconds(1).after_now());
        outbound.record_transferred(250);

        let mut log = mock_client.drain_calls();
        let rx_calls = log.drain::<u64>("rx_test_bytes");
        let tx_calls = log.drain::<u64>("tx_test_bytes");

        assert_eq!(rx_calls.len(), 1);
        assert_matches!(rx_calls[0], TimeMatrixCall::Fold(timed) if *timed.inner() == 500);

        assert_eq!(tx_calls.len(), 1);
        assert_matches!(tx_calls[0], TimeMatrixCall::Fold(timed) if *timed.inner() == 250);

        assert_data_tree!(@executor exec, inspect, root: {
            inbound_stream: contains {
                total_bytes: 500u64,
            },
            outbound_stream: contains {
                total_bytes: 250u64,
            },
        });
    }
}
