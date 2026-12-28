// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::accessor::{BatchIterator, BatchIteratorConfig, PerformanceConfig};
use crate::diagnostics::{AccessorStats, BatchIteratorConnectionStats};
use crate::events::router::EventConsumer;
use crate::events::types::{Event, EventPayload, InspectSinkRequestedPayload};
use crate::identity::ComponentIdentity;
use crate::inspect::reader::stream_filtered_inspect_data;
use crate::inspect::repository::InspectRepository;
use crate::inspect::servers::InspectSinkServer;
use crate::pipeline::Pipeline;
use diagnostics_assertions::{AnyProperty, assert_data_tree};
use fidl::endpoints::{ClientEnd, create_proxy_and_stream};
use fidl_fuchsia_diagnostics::{
    BatchIteratorMarker, BatchIteratorProxy, Format, FormattedContent, StreamMode,
};
use fidl_fuchsia_inspect::{InspectSinkMarker, InspectSinkPublishRequest, TreeMarker};
use fuchsia_async::{self as fasync, Task};
use fuchsia_inspect::Inspector;
use fuchsia_trace as ftrace;
use futures::StreamExt;
use moniker::ExtendedMoniker;
use selectors::VerboseError;
use serde_json::json;
use std::num::NonZero;
use std::sync::Arc;

pub const TEST_URL: &str = "fuchsia-pkg://test";
pub const BATCH_RETRIEVAL_TIMEOUT_SECONDS: i64 = 300;

pub fn inspector_for_reader_test() -> Inspector {
    let inspector = Inspector::default();
    let root = inspector.root();
    let child_1 = root.create_child("child_1");
    child_1.record_int("some-int", 2);
    let child_1_1 = child_1.create_child("child_1_1");
    child_1_1.record_int("some-int", 3);
    child_1_1.record_int("not-wanted-int", 4);
    root.record(child_1_1);
    root.record(child_1);
    let child_2 = root.create_child("child_2");
    child_2.record_int("some-int", 2);
    root.record(child_2);
    inspector
}

pub enum VerifyMode {
    ExpectSuccess,
    ExpectComponentFailure,
}

/// Verify that data can be read via `InspectRepository`, and that `AccessorStats` are updated
/// accordingly.
pub async fn verify_reader(tree_client: ClientEnd<TreeMarker>) {
    verify_reader_with_mode(tree_client, VerifyMode::ExpectSuccess).await;
}

pub async fn verify_reader_with_mode(tree_client: ClientEnd<TreeMarker>, mode: VerifyMode) {
    let child_1_1_selector =
        selectors::parse_selector::<VerboseError>(r#"*:root/child_1/*:some-int"#).unwrap();
    let child_2_selector =
        selectors::parse_selector::<VerboseError>(r#"test_component:root/child_2:*"#).unwrap();

    let static_selectors_opt = Some(vec![child_1_1_selector, child_2_selector]);

    let pipeline = Arc::new(Pipeline::for_test(static_selectors_opt));
    let inspect_repo =
        Arc::new(InspectRepository::new(vec![Arc::downgrade(&pipeline)], fasync::Scope::new()));

    // The moniker here is made up since the selector is a glob
    // selector, so any path would match.
    let component_id = ExtendedMoniker::parse_str("./test_component").unwrap();
    let inspector = Inspector::default();
    let root = inspector.root();
    let test_archive_accessor_node = root.create_child("test_archive_accessor_node");

    assert_data_tree!(inspector, root: {test_archive_accessor_node: {}});

    let test_accessor_stats = Arc::new(AccessorStats::new(test_archive_accessor_node));

    let test_batch_iterator_stats1 = Arc::new(test_accessor_stats.new_inspect_batch_iterator());

    assert_data_tree!(inspector, root: {
        test_archive_accessor_node: {
            connections_closed: 0u64,
            connections_opened: 0u64,
            inspect: {
                batch_iterator_connections: {
                    "0": {
                        get_next: {
                            terminal_responses: 0u64,
                            responses: 0u64,
                            requests: 0u64,
                        }
                    }
                },
                batch_iterator: {
                    connections_closed: 0u64,
                    connections_opened: 0u64,
                    get_next: {
                        time_usec: AnyProperty,
                        requests: 0u64,
                        responses: 0u64,
                        result_count: 0u64,
                        result_errors: 0u64,
                    }
                },
                component_timeouts_count: 0u64,
                reader_servers_constructed: 1u64,
                reader_servers_destroyed: 0u64,
                schema_truncation_count: 0u64,
                max_snapshot_sizes_bytes: AnyProperty,
                snapshot_schema_truncation_percentage: AnyProperty,
            },
            logs: {
                batch_iterator_connections: {},
                batch_iterator: {
                    connections_closed: 0u64,
                    connections_opened: 0u64,
                    get_next: {
                        requests: 0u64,
                        responses: 0u64,
                        result_count: 0u64,
                        result_errors: 0u64,
                        time_usec: AnyProperty,
                    }
                },
                component_timeouts_count: 0u64,
                reader_servers_constructed: 0u64,
                reader_servers_destroyed: 0u64,
                max_snapshot_sizes_bytes: AnyProperty,
                snapshot_schema_truncation_percentage: AnyProperty,
                schema_truncation_count: 0u64,
            },
            stream_diagnostics_requests: 0u64,
        },
    });

    let inspector_arc = Arc::new(inspector);

    let identity = Arc::new(ComponentIdentity::new(component_id, TEST_URL));

    let (proxy, request_stream) = create_proxy_and_stream::<InspectSinkMarker>();
    proxy
        .publish(InspectSinkPublishRequest { tree: Some(tree_client), ..Default::default() })
        .unwrap();

    let scope = fasync::Scope::new();
    let inspect_sink_server =
        Arc::new(InspectSinkServer::new(Arc::clone(&inspect_repo), scope.new_child()));
    Arc::clone(&inspect_sink_server).handle(Event {
        timestamp: zx::BootInstant::get(),
        payload: EventPayload::InspectSinkRequested(InspectSinkRequestedPayload {
            component: Arc::clone(&identity),
            request_stream,
        }),
    });

    drop(proxy);

    scope.close().await;

    let expected_get_next_result_errors = match mode {
        VerifyMode::ExpectComponentFailure => 1u64,
        _ => 0u64,
    };

    {
        let result_json = read_snapshot(
            Arc::clone(&inspect_repo),
            Arc::clone(&pipeline),
            Arc::clone(&inspector_arc),
            test_batch_iterator_stats1,
        )
        .await;

        let result_array = result_json.as_array().expect("unit test json should be array.");
        assert_eq!(result_array.len(), 1, "Expect only one schema to be returned.");

        let result_map =
            result_array[0].as_object().expect("entries in the schema array are json objects.");

        let result_payload =
            result_map.get("payload").expect("diagnostics schema requires payload entry.");

        let expected_payload = match mode {
            VerifyMode::ExpectSuccess => json!({
                "root": {
                    "child_1": {
                        "child_1_1": {
                            "some-int": 3
                        }
                    },
                    "child_2": {
                        "some-int": 2
                    }
                }
            }),
            VerifyMode::ExpectComponentFailure => json!(null),
        };
        assert_eq!(*result_payload, expected_payload);

        // stream_diagnostics_requests is 0 since its tracked via archive_accessor server,
        // which isn't running in this unit test.
        assert_data_tree!(Arc::clone(&inspector_arc), root: {
            test_archive_accessor_node: {
                connections_closed: 0u64,
                connections_opened: 0u64,
                inspect: {
                    batch_iterator_connections: {},
                    batch_iterator: {
                        connections_closed: 1u64,
                        connections_opened: 1u64,
                        get_next: {
                            time_usec: AnyProperty,
                            requests: 2u64,
                            responses: 2u64,
                            result_count: 1u64,
                            result_errors: expected_get_next_result_errors,
                        }
                    },
                    component_timeouts_count: 0u64,
                    component_time_usec: AnyProperty,
                    reader_servers_constructed: 1u64,
                    reader_servers_destroyed: 1u64,
                    schema_truncation_count: 0u64,
                    max_snapshot_sizes_bytes: AnyProperty,
                    snapshot_schema_truncation_percentage: AnyProperty,
                    longest_processing_times: contains {
                        "test_component": contains {
                            "@time": AnyProperty,
                            duration_seconds: AnyProperty,
                        }
                    },
                },
                logs: {
                    batch_iterator_connections: {},
                    batch_iterator: {
                        connections_closed: 0u64,
                        connections_opened: 0u64,
                        get_next: {
                            requests: 0u64,
                            responses: 0u64,
                            result_count: 0u64,
                            result_errors: 0u64,
                            time_usec: AnyProperty,
                        }
                    },
                    component_timeouts_count: 0u64,
                    reader_servers_constructed: 0u64,
                    reader_servers_destroyed: 0u64,
                    max_snapshot_sizes_bytes: AnyProperty,
                    snapshot_schema_truncation_percentage: AnyProperty,
                    schema_truncation_count: 0u64,
                },
                stream_diagnostics_requests: 0u64,
            },
        });
    }

    let test_batch_iterator_stats2 = Arc::new(test_accessor_stats.new_inspect_batch_iterator());

    inspect_repo.terminate_inspect(identity);
    {
        let result_json = read_snapshot(
            Arc::clone(&inspect_repo),
            Arc::clone(&pipeline),
            Arc::clone(&inspector_arc),
            test_batch_iterator_stats2,
        )
        .await;

        let result_array = result_json.as_array().expect("unit test json should be array.");
        assert_eq!(result_array.len(), 0, "Expect no schemas to be returned.");

        assert_data_tree!(Arc::clone(&inspector_arc), root: {
            test_archive_accessor_node: {
                connections_closed: 0u64,
                connections_opened: 0u64,
                inspect: {
                    batch_iterator_connections: {},
                    batch_iterator: {
                        connections_closed: 2u64,
                        connections_opened: 2u64,
                        get_next: {
                            time_usec: AnyProperty,
                            requests: 3u64,
                            responses: 3u64,
                            result_count: 1u64,
                            result_errors: expected_get_next_result_errors,
                        }
                    },
                    component_timeouts_count: 0u64,
                    component_time_usec: AnyProperty,
                    reader_servers_constructed: 2u64,
                    reader_servers_destroyed: 2u64,
                    schema_truncation_count: 0u64,
                    max_snapshot_sizes_bytes: AnyProperty,
                    snapshot_schema_truncation_percentage: AnyProperty,
                    longest_processing_times: contains {
                        "test_component": contains {
                            "@time": AnyProperty,
                            duration_seconds: AnyProperty,
                        }
                    },
                },
                logs: {
                    batch_iterator_connections: {},
                    batch_iterator: {
                        connections_closed: 0u64,
                        connections_opened: 0u64,
                        get_next: {
                            requests: 0u64,
                            responses: 0u64,
                            result_count: 0u64,
                            result_errors: 0u64,
                            time_usec: AnyProperty,
                        }
                    },
                    component_timeouts_count: 0u64,
                    reader_servers_constructed: 0u64,
                    reader_servers_destroyed: 0u64,
                    max_snapshot_sizes_bytes: AnyProperty,
                    snapshot_schema_truncation_percentage: AnyProperty,
                    schema_truncation_count: 0u64,
                },
                stream_diagnostics_requests: 0u64,
            },
        });
    }
}

pub fn start_snapshot(
    inspect_repo: Arc<InspectRepository>,
    pipeline: Arc<Pipeline>,
    stats: Arc<BatchIteratorConnectionStats>,
) -> (BatchIteratorProxy, Task<()>) {
    let test_performance_config = PerformanceConfig {
        batch_timeout_sec: BATCH_RETRIEVAL_TIMEOUT_SECONDS,
        aggregated_content_limit_bytes: None,
        maximum_concurrent_snapshots_per_reader: 4,
    };

    let trace_id = ftrace::Id::new();
    let static_hierarchy_allowlist = pipeline.static_hierarchy_allowlist();
    let inspect_stream = stream_filtered_inspect_data(
        inspect_repo.fetch_inspect_data(&None, static_hierarchy_allowlist),
        test_performance_config,
        Arc::clone(&stats),
        trace_id,
    );
    let (consumer, batch_iterator_requests) = create_proxy_and_stream::<BatchIteratorMarker>();
    (
        consumer,
        Task::spawn(async {
            BatchIterator::new(
                inspect_stream,
                batch_iterator_requests.peekable(),
                StreamMode::Snapshot,
                stats,
                ftrace::Id::new(),
                BatchIteratorConfig {
                    format: Format::Json,
                    per_component_byte_limit: None,
                    offload_worker: None,
                    max_concurrent_serializations: NonZero::<usize>::MIN,
                },
            )
            .unwrap()
            .run()
            .await
            .unwrap()
        }),
    )
}

pub async fn read_snapshot(
    inspect_repo: Arc<InspectRepository>,
    pipeline: Arc<Pipeline>,
    _test_inspector: Arc<Inspector>,
    stats: Arc<BatchIteratorConnectionStats>,
) -> serde_json::Value {
    let (consumer, server) = start_snapshot(inspect_repo, pipeline, stats);

    let mut result_vec: Vec<String> = Vec::new();
    loop {
        let next_batch: Vec<FormattedContent> = consumer.get_next().await.unwrap().unwrap();

        if next_batch.is_empty() {
            break;
        }
        for formatted_content in next_batch {
            match formatted_content {
                FormattedContent::Json(data) => {
                    let mut buf = vec![0; data.size as usize];
                    data.vmo.read(&mut buf, 0).expect("reading vmo");
                    let hierarchy_string = std::str::from_utf8(&buf).unwrap();
                    result_vec.push(hierarchy_string.to_string());
                }
                _ => panic!("test only produces json formatted data"),
            }
        }
    }

    // ensures connection is marked as closed, wait for stream to terminate
    drop(consumer);
    server.await;

    let result_string = format!("[{}]", result_vec.join(","));
    serde_json::from_str(&result_string).unwrap_or_else(|_| {
        panic!("unit tests shouldn't be creating malformed json: {result_string}")
    })
}

pub async fn read_snapshot_verify_batch_count_and_batch_size(
    inspect_repo: Arc<InspectRepository>,
    pipeline: Arc<Pipeline>,
    expected_batch_sizes: Vec<usize>,
    stats: Arc<BatchIteratorConnectionStats>,
) -> serde_json::Value {
    let (consumer, server) = start_snapshot(inspect_repo, pipeline, stats);

    let mut result_vec: Vec<String> = Vec::new();
    let mut batch_counts = Vec::new();
    loop {
        let next_batch: Vec<FormattedContent> = consumer.get_next().await.unwrap().unwrap();

        if next_batch.is_empty() {
            assert_eq!(expected_batch_sizes, batch_counts);
            break;
        }

        batch_counts.push(next_batch.len());

        for formatted_content in next_batch {
            match formatted_content {
                FormattedContent::Json(data) => {
                    let mut buf = vec![0; data.size as usize];
                    data.vmo.read(&mut buf, 0).expect("reading vmo");
                    let hierarchy_string = std::str::from_utf8(&buf).unwrap();
                    result_vec.push(hierarchy_string.to_string());
                }
                _ => panic!("test only produces json formatted data"),
            }
        }
    }

    // ensures connection is marked as closed, wait for stream to terminate
    drop(consumer);
    server.await;

    let result_string = format!("[{}]", result_vec.join(","));
    serde_json::from_str(&result_string).unwrap_or_else(|_| {
        panic!("unit tests shouldn't be creating malformed json: {result_string}")
    })
}
