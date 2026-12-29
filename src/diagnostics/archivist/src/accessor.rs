// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::constants::FORMATTED_CONTENT_CHUNK_SIZE_TARGET;
use crate::diagnostics::{BatchIteratorConnectionStats, TRACE_CATEGORY};
use crate::error::AccessorError;
use crate::formatter::{
    FormattedStream, FxtPacketSerializer, JsonPacketSerializer, SerializedVmo, new_batcher,
};
use crate::inspect::offload::{InspectOffloadWorker, run_maybe_offloaded};
use crate::inspect::reader::stream_filtered_inspect_data_with_offload;
use crate::inspect::repository::InspectRepository;
use crate::logs::repository::LogsRepository;
use crate::logs::servers::LogStreamServer;
use crate::logs::shared_buffer::FilterCursor;
use crate::pipeline::Pipeline;
use diagnostics_data::{Data, DiagnosticsData, ExtendedMoniker, Metadata};
use fidl::endpoints::{ControlHandle, RequestStream};
use fidl_fuchsia_diagnostics::{
    ArchiveAccessorRequest, ArchiveAccessorRequestStream, BatchIteratorControlHandle,
    BatchIteratorRequest, BatchIteratorRequestStream, ClientSelectorConfiguration,
    ComponentSelector, DataType, Format, FormattedContent, PerformanceConfiguration, Selector,
    SelectorArgument, StreamMode, StreamParameters, StringSelector, TreeSelector,
    TreeSelectorUnknown,
};
use fidl_fuchsia_diagnostics_host as fhost;
use fidl_fuchsia_mem::Buffer;
use fuchsia_async as fasync;
use fuchsia_inspect::NumericProperty;
use fuchsia_sync::Mutex;
use fuchsia_trace as ftrace;
use futures::StreamExt;
use futures::future::{Either, select};
use futures::prelude::*;
use futures::stream::Peekable;
use log::warn;
use selectors::FastError;
use serde::Serialize;
use std::collections::HashMap;
use std::num::NonZero;
use std::pin::{Pin, pin};
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Copy, Clone)]
pub struct BatchRetrievalTimeout(i64);

impl BatchRetrievalTimeout {
    pub fn from_seconds(s: i64) -> Self {
        Self(s)
    }

    #[cfg(test)]
    pub fn max() -> Self {
        Self::from_seconds(-1)
    }

    pub fn seconds(&self) -> i64 {
        if self.0 > 0 { self.0 } else { i64::MAX }
    }
}

/// The limits that an [`ArchiveAccessorServer`] applies to each reader: how many components it
/// snapshots at a time, and the batch timeout of a request that sets none.
#[derive(Clone, Copy)]
struct AccessorPerformanceDefaults {
    maximum_concurrent_snapshots_per_reader: u64,
    default_batch_timeout_seconds: BatchRetrievalTimeout,
}

/// ArchiveAccessorServer represents an incoming connection from a client to an Archivist
/// instance, through which the client may make Reader requests to the various data
/// sources the Archivist offers.
pub struct ArchiveAccessorServer {
    inspect_repository: Arc<InspectRepository>,
    logs_repository: Arc<LogsRepository>,
    performance_defaults: AccessorPerformanceDefaults,
    scope: fasync::Scope,
    inspect_offload_worker: InspectOffloadWorker,
}

fn validate_and_parse_selectors(
    selector_args: Vec<SelectorArgument>,
) -> Result<Vec<Selector>, AccessorError> {
    let mut selectors = vec![];
    let mut errors = vec![];

    if selector_args.is_empty() {
        return Err(AccessorError::EmptySelectors);
    }

    for selector_arg in selector_args {
        match selectors::take_from_argument::<FastError>(selector_arg) {
            Ok(s) => selectors.push(s),
            Err(e) => errors.push(e),
        }
    }

    if !errors.is_empty() {
        warn!(errors:?; "Found errors in selector arguments");
    }

    Ok(selectors)
}

fn validate_and_parse_log_selectors(
    selector_args: Vec<SelectorArgument>,
) -> Result<Vec<ComponentSelector>, AccessorError> {
    // Only accept selectors of the type: `component:root` for logs for now.
    let selectors = validate_and_parse_selectors(selector_args)?;
    let mut component_selectors = Vec::with_capacity(selectors.len());
    for selector in selectors {
        // Unwrap safe: Previous validation discards any selector without a node.
        let tree_selector = selector.tree_selector.as_ref().unwrap();
        match tree_selector {
            TreeSelector::PropertySelector(_) => {
                return Err(AccessorError::InvalidLogSelector);
            }
            TreeSelector::SubtreeSelector(subtree_selector) => {
                if subtree_selector.node_path.len() != 1 {
                    return Err(AccessorError::InvalidLogSelector);
                }
                match &subtree_selector.node_path[0] {
                    StringSelector::ExactMatch(val) if val == "root" => {}
                    StringSelector::StringPattern(val) if val == "root" => {}
                    _ => {
                        return Err(AccessorError::InvalidLogSelector);
                    }
                }
            }
            TreeSelectorUnknown!() => {}
        }
        component_selectors.push(selector.component_selector.unwrap());
    }
    Ok(component_selectors)
}

impl ArchiveAccessorServer {
    /// Create a new accessor for interacting with the archivist's data. The pipeline
    /// parameter determines which static configurations scope/restrict the visibility of
    /// data accessed by readers spawned by this accessor.
    pub fn new(
        inspect_repository: Arc<InspectRepository>,
        logs_repository: Arc<LogsRepository>,
        maximum_concurrent_snapshots_per_reader: u64,
        default_batch_timeout_seconds: BatchRetrievalTimeout,
        scope: fasync::Scope,
    ) -> Self {
        ArchiveAccessorServer {
            inspect_repository,
            logs_repository,
            performance_defaults: AccessorPerformanceDefaults {
                maximum_concurrent_snapshots_per_reader,
                default_batch_timeout_seconds,
            },
            scope,
            inspect_offload_worker: InspectOffloadWorker::default(),
        }
    }

    async fn spawn<R: ArchiveAccessorWriter + Send>(
        pipeline: Arc<Pipeline>,
        inspect_repo: Arc<InspectRepository>,
        log_repo: Arc<LogsRepository>,
        requests: R,
        params: StreamParameters,
        performance_defaults: AccessorPerformanceDefaults,
        inspect_offload_worker: InspectOffloadWorker,
    ) -> Result<(), AccessorError> {
        let format = params.format.ok_or(AccessorError::MissingFormat)?;
        if !matches!(format, Format::Json | Format::Cbor | Format::Fxt) {
            return Err(AccessorError::UnsupportedFormat);
        }
        let mode = params.stream_mode.ok_or(AccessorError::MissingMode)?;

        let performance_config: PerformanceConfig = PerformanceConfig::new(
            &params,
            performance_defaults.maximum_concurrent_snapshots_per_reader,
            performance_defaults.default_batch_timeout_seconds,
        )?;

        let trace_id = ftrace::Id::new();
        match params.data_type.ok_or(AccessorError::MissingDataType)? {
            DataType::Inspect => {
                if !pipeline.inspect_enabled() {
                    return Err(AccessorError::InspectNotSupported);
                }
                let _trace_guard = ftrace::async_enter!(
                    trace_id,
                    TRACE_CATEGORY,
                    c"ArchiveAccessorServer::spawn",
                    "data_type" => "Inspect",
                    "trace_id" => u64::from(trace_id)
                );
                if !matches!(mode, StreamMode::Snapshot) {
                    return Err(AccessorError::UnsupportedMode);
                }
                let stats = Arc::new(pipeline.accessor_stats().new_inspect_batch_iterator());

                let selectors =
                    params.client_selector_configuration.ok_or(AccessorError::MissingSelectors)?;

                let selectors = match selectors {
                    ClientSelectorConfiguration::Selectors(selectors) => {
                        Some(validate_and_parse_selectors(selectors)?)
                    }
                    ClientSelectorConfiguration::SelectAll(_) => None,
                    _ => return Err(AccessorError::InvalidSelectors("unrecognized selectors")),
                };

                let static_hierarchy_allowlist = pipeline.static_hierarchy_allowlist();
                let unpopulated_container_vec =
                    inspect_repo.fetch_inspect_data(&selectors, static_hierarchy_allowlist);
                drop(selectors);

                let per_component_budget_opt = if unpopulated_container_vec.is_empty() {
                    None
                } else {
                    performance_config
                        .aggregated_content_limit_bytes
                        .map(|limit| (limit as usize) / unpopulated_container_vec.len())
                };

                if let Some(max_snapshot_size) = performance_config.aggregated_content_limit_bytes {
                    stats.global_stats().record_max_snapshot_size_config(max_snapshot_size);
                }
                // The product configuration does not rule out 0.
                let max_concurrent_serializations = NonZero::new(
                    performance_config.maximum_concurrent_snapshots_per_reader as usize,
                )
                .unwrap_or(NonZero::new(1).unwrap());
                BatchIterator::new(
                    stream_filtered_inspect_data_with_offload(
                        unpopulated_container_vec,
                        performance_config,
                        Arc::clone(&stats),
                        trace_id,
                        Some(inspect_offload_worker.clone()),
                    ),
                    requests,
                    mode,
                    stats,
                    trace_id,
                    BatchIteratorConfig {
                        format,
                        per_component_byte_limit: per_component_budget_opt,
                        offload_worker: Some(inspect_offload_worker),
                        max_concurrent_serializations,
                    },
                )?
                .run()
                .await
            }
            DataType::Logs => {
                if !pipeline.logs_enabled() {
                    return Err(AccessorError::LogsNotSupported);
                }
                if format == Format::Cbor {
                    // CBOR is not supported for logs
                    return Err(AccessorError::UnsupportedFormat);
                }
                let _trace_guard = ftrace::async_enter!(
                    trace_id,
                    TRACE_CATEGORY,
                    c"ArchiveAccessorServer::spawn",
                    "data_type" => "Logs",
                    // An async duration cannot have multiple concurrent child async durations
                    // so we include the nonce as metadata to manually determine relationship.
                    "trace_id" => u64::from(trace_id)
                );
                let stats = Arc::new(pipeline.accessor_stats().new_logs_batch_iterator());
                let selectors = match params.client_selector_configuration {
                    Some(ClientSelectorConfiguration::Selectors(selectors)) => {
                        validate_and_parse_log_selectors(selectors)?
                    }
                    Some(ClientSelectorConfiguration::SelectAll(_)) => Vec::new(),
                    _ => return Err(AccessorError::InvalidSelectors("unrecognized selectors")),
                };
                match format {
                    Format::Fxt => {
                        let cursor = log_repo.logs_cursor_raw(mode, selectors);
                        match requests.into_socket_or_channel() {
                            Either::Left(socket) => {
                                LogStreamServer::stream_logs_with_manifest(socket, cursor).await?;
                            }
                            Either::Right(channel) => {
                                BatchIterator::new_serving_fxt(
                                    cursor,
                                    channel,
                                    mode,
                                    stats,
                                    trace_id,
                                    performance_config,
                                    true,
                                )?
                                .run()
                                .await?;
                            }
                        }
                        Ok(())
                    }
                    Format::Json => {
                        let logs = Box::pin(log_repo.logs_cursor(mode, selectors));
                        BatchIterator::new_serving_arrays(logs, requests, mode, stats, trace_id)?
                            .run()
                            .await?;
                        Ok(())
                    }
                    // TODO(https://fxbug.dev/401548725): Remove this from the FIDL definition.
                    Format::Text => Err(AccessorError::UnsupportedFormat),
                    Format::Cbor => unreachable!("CBOR is not supported for logs"),
                }
            }
        }
    }

    /// Spawn an instance `fidl_fuchsia_diagnostics/Archive` that allows clients to open
    /// reader session to diagnostics data.
    pub fn spawn_server<RequestStream>(&self, pipeline: Arc<Pipeline>, mut stream: RequestStream)
    where
        RequestStream: ArchiveAccessorTranslator + Send + 'static,
        <RequestStream as ArchiveAccessorTranslator>::InnerDataRequestChannel:
            ArchiveAccessorWriter + Send,
    {
        // Self isn't guaranteed to live into the exception handling of the async block. We need to clone self
        // to have a version that can be referenced in the exception handling.
        let log_repo = Arc::clone(&self.logs_repository);
        let inspect_repo = Arc::clone(&self.inspect_repository);
        let inspect_offload_worker = self.inspect_offload_worker.clone();
        let performance_defaults = self.performance_defaults;
        let scope = self.scope.to_handle();
        self.scope.spawn(async move {
            let stats = pipeline.accessor_stats();
            stats.global_stats.connections_opened.add(1);
            while let Some(request) = stream.next().await {
                let control_handle = request.iterator.get_control_handle();
                stats.global_stats.stream_diagnostics_requests.add(1);
                let pipeline = Arc::clone(&pipeline);

                // Store the batch iterator task so that we can ensure that the client finishes
                // draining items through it when a Controller#Stop call happens. For example,
                // this allows tests to fetch all isolated logs before finishing.
                let inspect_repo_for_task = Arc::clone(&inspect_repo);
                let log_repo_for_task = Arc::clone(&log_repo);
                let inspect_offload_worker_for_task = inspect_offload_worker.clone();
                scope.spawn(async move {
                    if let Err(e) = Self::spawn(
                        pipeline,
                        inspect_repo_for_task,
                        log_repo_for_task,
                        request.iterator,
                        request.parameters,
                        performance_defaults,
                        inspect_offload_worker_for_task,
                    )
                    .await
                        && let Some(control) = control_handle
                    {
                        e.close(control);
                    }
                });
            }
            pipeline.accessor_stats().global_stats.connections_closed.add(1);
        });
    }
}

pub trait ArchiveAccessorWriter {
    /// Writes diagnostics data to the remote side.
    fn write(
        &mut self,
        results: Vec<FormattedContent>,
    ) -> impl Future<Output = Result<(), IteratorError>> + Send;

    /// Converts the writer into either a socket or the original writer.
    /// Returns `Left(socket)` if the writer can be converted to a socket,
    /// or `Right(writer)` if it cannot.
    fn into_socket_or_channel(self) -> Either<fuchsia_async::Socket, Self>
    where
        Self: Sized,
    {
        Either::Right(self)
    }

    /// Waits for a buffer to be available for writing into. For sockets, this is a no-op.
    fn wait_for_buffer(&mut self) -> impl Future<Output = anyhow::Result<()>> + Send {
        futures::future::ready(Ok(()))
    }

    /// Takes the control handle from the FIDL stream (or returns None
    /// if the handle has already been taken, or if this is a socket.
    fn get_control_handle(&self) -> Option<BatchIteratorControlHandle> {
        None
    }

    /// Sends an on ready event.
    fn maybe_respond_ready(&mut self) -> impl Future<Output = Result<(), AccessorError>> + Send {
        futures::future::ready(Ok(()))
    }

    /// Waits for ZX_ERR_PEER_CLOSED
    fn wait_for_close(&mut self) -> impl Future<Output = ()> + Send;
}

fn get_buffer_from_formatted_content(
    content: fidl_fuchsia_diagnostics::FormattedContent,
) -> Result<Buffer, AccessorError> {
    match content {
        FormattedContent::Json(json) => Ok(json),
        FormattedContent::Fxt(vmo) => {
            let size = vmo.get_content_size().map_err(AccessorError::VmoSize)?;
            Ok(fidl_fuchsia_mem::Buffer { vmo, size })
        }
        _ => Err(AccessorError::UnsupportedFormat),
    }
}

impl ArchiveAccessorWriter for fuchsia_async::Socket {
    async fn write(&mut self, data: Vec<FormattedContent>) -> Result<(), IteratorError> {
        if data.is_empty() {
            return Err(IteratorError::PeerClosed);
        }
        let mut buf = vec![0];
        for value in data {
            let data = get_buffer_from_formatted_content(value)?;
            buf.resize(data.size as usize, 0);
            data.vmo.read(&mut buf, 0)?;
            let res = self.write_all(&buf).await;
            if res.is_err() {
                // connection probably closed.
                break;
            }
        }
        Ok(())
    }

    fn into_socket_or_channel(self) -> Either<fuchsia_async::Socket, Self> {
        Either::Left(self)
    }

    async fn wait_for_close(&mut self) {
        let _ = self.on_closed().await;
    }
}

#[derive(Error, Debug)]
pub enum IteratorError {
    #[error("Peer closed")]
    PeerClosed,
    #[error(transparent)]
    Ipc(#[from] fidl::Error),
    #[error(transparent)]
    AccessorError(#[from] AccessorError),
    // This error should be unreachable. We should never
    // fail to read from a VMO that we created, but the type system
    // requires us to handle this.
    #[error("Error reading from VMO: {}", source)]
    VmoReadError {
        #[from]
        source: zx::Status,
    },
}

impl<T: ArchiveAccessorWriter, Y: ArchiveAccessorWriter> ArchiveAccessorWriter for Either<T, Y> {
    fn write(
        &mut self,
        results: Vec<FormattedContent>,
    ) -> impl Future<Output = Result<(), IteratorError>> + Send {
        match self {
            Either::Left(value) => Either::Left(value.write(results)),
            Either::Right(value) => Either::Right(value.write(results)),
        }
    }

    /// Converts the writer into either a socket or the original writer.
    /// Returns `Left(socket)` if the writer can be converted to a socket,
    /// or `Right(writer)` if it cannot.
    fn into_socket_or_channel(self) -> Either<fuchsia_async::Socket, Self>
    where
        Self: Sized,
    {
        match self {
            Either::Left(value) => match value.into_socket_or_channel() {
                Either::Left(socket) => Either::Left(socket),
                Either::Right(original) => Either::Right(Either::Left(original)),
            },
            Either::Right(value) => match value.into_socket_or_channel() {
                Either::Left(socket) => Either::Left(socket),
                Either::Right(original) => Either::Right(Either::Right(original)),
            },
        }
    }

    fn wait_for_buffer(&mut self) -> impl Future<Output = anyhow::Result<()>> + Send {
        match self {
            Either::Left(value) => Either::Left(value.wait_for_buffer()),
            Either::Right(value) => Either::Right(value.wait_for_buffer()),
        }
    }

    fn get_control_handle(&self) -> Option<BatchIteratorControlHandle> {
        match self {
            Either::Left(value) => value.get_control_handle(),
            Either::Right(value) => value.get_control_handle(),
        }
    }

    fn maybe_respond_ready(&mut self) -> impl Future<Output = Result<(), AccessorError>> + Send {
        match self {
            Either::Left(value) => Either::Left(value.maybe_respond_ready()),
            Either::Right(value) => Either::Right(value.maybe_respond_ready()),
        }
    }

    fn wait_for_close(&mut self) -> impl Future<Output = ()> + Send {
        match self {
            Either::Left(value) => Either::Left(value.wait_for_close()),
            Either::Right(value) => Either::Right(value.wait_for_close()),
        }
    }
}

impl ArchiveAccessorWriter for Peekable<BatchIteratorRequestStream> {
    async fn write(&mut self, data: Vec<FormattedContent>) -> Result<(), IteratorError> {
        loop {
            match self.next().await {
                Some(Ok(BatchIteratorRequest::GetNext { responder })) => {
                    responder.send(Ok(data))?;
                    return Ok(());
                }
                Some(Ok(BatchIteratorRequest::WaitForReady { responder })) => {
                    responder.send()?;
                }
                Some(Ok(BatchIteratorRequest::_UnknownMethod { method_type, ordinal, .. })) => {
                    warn!(method_type:?, ordinal; "Got unknown interaction on BatchIterator");
                    return Err(IteratorError::PeerClosed);
                }
                Some(Err(err)) => return Err(err.into()),
                None => {
                    return Err(IteratorError::PeerClosed);
                }
            }
        }
    }

    async fn maybe_respond_ready(&mut self) -> Result<(), AccessorError> {
        let mut this = Pin::new(self);
        if matches!(this.as_mut().peek().await, Some(Ok(BatchIteratorRequest::WaitForReady { .. })))
        {
            let Some(Ok(BatchIteratorRequest::WaitForReady { responder })) = this.next().await
            else {
                unreachable!("We already checked the next request was WaitForReady");
            };
            responder.send()?;
        }
        Ok(())
    }

    async fn wait_for_buffer(&mut self) -> anyhow::Result<()> {
        let this = Pin::new(self);
        match this.peek().await {
            Some(Ok(_)) => Ok(()),
            _ => Err(IteratorError::PeerClosed.into()),
        }
    }

    fn get_control_handle(&self) -> Option<BatchIteratorControlHandle> {
        Some(self.get_ref().control_handle())
    }

    async fn wait_for_close(&mut self) {
        let _ = self.get_ref().control_handle().on_closed().await;
    }
}

pub struct ArchiveIteratorRequest<R> {
    parameters: StreamParameters,
    iterator: R,
}

/// Translation trait used to support both remote and
/// local ArchiveAccessor implementations.
pub trait ArchiveAccessorTranslator {
    type InnerDataRequestChannel;
    fn next(
        &mut self,
    ) -> impl Future<Output = Option<ArchiveIteratorRequest<Self::InnerDataRequestChannel>>> + Send;
}

impl ArchiveAccessorTranslator for fhost::ArchiveAccessorRequestStream {
    type InnerDataRequestChannel = fuchsia_async::Socket;

    async fn next(&mut self) -> Option<ArchiveIteratorRequest<Self::InnerDataRequestChannel>> {
        match StreamExt::next(self).await {
            Some(Ok(fhost::ArchiveAccessorRequest::StreamDiagnostics {
                parameters,
                responder,
                stream,
            })) => {
                // It's fine for the client to send us a socket
                // and discard the channel without waiting for a response.
                // Future communication takes place over the socket so
                // the client may opt to use this as an optimization.
                let _ = responder.send();
                Some(ArchiveIteratorRequest {
                    iterator: fuchsia_async::Socket::from_socket(stream),
                    parameters,
                })
            }
            _ => None,
        }
    }
}

impl ArchiveAccessorTranslator for ArchiveAccessorRequestStream {
    type InnerDataRequestChannel =
        Either<Peekable<BatchIteratorRequestStream>, fuchsia_async::Socket>;

    async fn next(&mut self) -> Option<ArchiveIteratorRequest<Self::InnerDataRequestChannel>> {
        loop {
            match StreamExt::next(self).await {
                Some(Ok(ArchiveAccessorRequest::StreamDiagnostics {
                    control_handle: _,
                    result_stream,
                    stream_parameters,
                })) => {
                    return Some(ArchiveIteratorRequest {
                        iterator: Either::Left(result_stream.into_stream().peekable()),
                        parameters: stream_parameters,
                    });
                }
                Some(Ok(ArchiveAccessorRequest::StreamDiagnosticsToSocket {
                    stream,
                    stream_parameters,
                    responder,
                })) => {
                    // It's fine for the client to send us a socket
                    // and discard the channel without waiting for a response.
                    // Future communication takes place over the socket so
                    // the client may opt to use this as an optimization.
                    let _ = responder.send();
                    return Some(ArchiveIteratorRequest {
                        iterator: Either::Right(fuchsia_async::Socket::from_socket(stream)),
                        parameters: stream_parameters,
                    });
                }
                Some(Ok(ArchiveAccessorRequest::WaitForReady { responder })) => {
                    let _ = responder.send();
                }
                _ => return None,
            }
        }
    }
}
struct SchemaTruncationCounter {
    truncated_schemas: u64,
    total_schemas: u64,
}

impl SchemaTruncationCounter {
    pub fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self { truncated_schemas: 0, total_schemas: 0 }))
    }
}

pub(crate) struct BatchIterator<R> {
    requests: R,
    stats: Arc<BatchIteratorConnectionStats>,
    data: FormattedStream,
    truncation_counter: Option<Arc<Mutex<SchemaTruncationCounter>>>,
    parent_trace_id: ftrace::Id,
}

/// Describes a schema that did not fit in what was left of its component's budget.
#[derive(Debug, PartialEq, Eq)]
struct BudgetExceeded {
    /// The total number of bytes that the schemas of the component may use.
    component_budget: usize,
    /// The bytes of the budget that the earlier schemas of the component had left.
    remaining_budget: usize,
    /// The serialized size of the schema, in bytes. Always larger than `remaining_budget`.
    schema_size: usize,
}

impl std::fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Schema failed to fit component budget. Component budget: {} bytes",
            self.component_budget
        )?;
        if self.remaining_budget < self.component_budget {
            write!(f, " ({} bytes remaining)", self.remaining_budget)?;
        }
        let excess = self.schema_size - self.remaining_budget;
        write!(f, ", schema size: {} bytes, exceeded by: {excess} bytes.", self.schema_size)
    }
}

// Checks if a given schema is within a component's budget. If it is, adds the size of the schema
// to the bytes used by the component and returns Ok. Otherwise leaves the used bytes untouched
// and returns the details of the budget that was exceeded.
fn maybe_update_budget(
    budget_map: &mut HashMap<ExtendedMoniker, usize>,
    moniker: &ExtendedMoniker,
    bytes: usize,
    byte_limit: usize,
) -> Result<(), BudgetExceeded> {
    let used_bytes = match budget_map.get_mut(moniker) {
        Some(used_bytes) => used_bytes,
        None => budget_map.entry(moniker.clone()).or_insert(0),
    };
    // `used_bytes` never exceeds `byte_limit`: it only grows by the size of schemas that fit.
    let remaining_budget = byte_limit - *used_bytes;
    if bytes > remaining_budget {
        Err(BudgetExceeded { component_budget: byte_limit, remaining_budget, schema_size: bytes })
    } else {
        *used_bytes += bytes;
        Ok(())
    }
}

/// An item of a [`BatchIterator`] that has been serialized but not counted yet.
struct SerializedItem<D: DiagnosticsData> {
    has_errors: bool,
    serialized: Result<SerializedVmo, AccessorError>,
    /// The item without its payload. Only set when there is a byte limit: an item that exceeds the
    /// limit is serialized again, with an error in place of its payload.
    retained: Option<Data<D>>,
}

/// Serializes one item of a [`BatchIterator`]. Does not depend on the other items, so several
/// items can be serialized at a time.
fn serialize_item<D: DiagnosticsData>(
    mut data: Data<D>,
    format: Format,
    retain_data_for_budget: bool,
) -> SerializedItem<D> {
    let has_errors = data.metadata.has_errors();
    let serialized = SerializedVmo::serialize(&data, D::DATA_TYPE, format);
    let retained = retain_data_for_budget.then(|| {
        data.payload = None;
        data
    });
    SerializedItem { has_errors, serialized, retained }
}

/// Counts a serialized item in `result_stats` and `truncation_counter`, and returns what to send
/// for it. Has to be called in the order of the stream, because earlier items use up the budget.
///
/// Without a byte limit, returns the serialized item. With one, the item has to fit into what
/// is left of its component's budget in `budget_tracker`. If it fits, its size is taken from
/// the budget and the serialized item is returned. If it does not, the budget stays as it was,
/// the payload is replaced by an error that says so, and the item is serialized again and
/// counted as truncated. Returns an error if a serialization fails.
fn finalize_serialized_item<D: DiagnosticsData>(
    item: SerializedItem<D>,
    format: Format,
    per_component_byte_limit_opt: Option<usize>,
    result_stats: &BatchIteratorConnectionStats,
    truncation_counter: &Mutex<SchemaTruncationCounter>,
    budget_tracker: &mut HashMap<ExtendedMoniker, usize>,
) -> Result<SerializedVmo, AccessorError> {
    let SerializedItem { has_errors, serialized, retained } = item;
    truncation_counter.lock().total_schemas += 1;
    if has_errors {
        result_stats.add_result_error();
    }

    let contents = serialized.inspect_err(|_| {
        result_stats.add_result_error();
    })?;
    result_stats.add_result(1);
    let (Some(byte_limit), Some(mut data)) = (per_component_byte_limit_opt, retained) else {
        return Ok(contents);
    };
    let Err(exceeded) =
        maybe_update_budget(budget_tracker, &data.moniker, contents.size as usize, byte_limit)
    else {
        return Ok(contents);
    };
    result_stats.add_schema_truncated();
    truncation_counter.lock().truncated_schemas += 1;
    data.drop_payload(exceeded.to_string());
    // TODO(66085): If a payload is truncated, cache the
    // new schema so that we can reuse if other schemas from
    // the same component get dropped.
    SerializedVmo::serialize(&data, D::DATA_TYPE, format)
}

/// How a [`BatchIterator`] made by [`BatchIterator::new`] serializes its items.
#[derive(Clone)]
pub(crate) struct BatchIteratorConfig {
    /// The format of every item.
    pub format: Format,
    /// The number of bytes that the items of one component may take together. An item that
    /// would exceed it is sent without its payload.
    pub per_component_byte_limit: Option<usize>,
    /// With a worker, every item is serialized as a job of that worker. Without one, it is
    /// serialized on the task that polls the iterator.
    pub offload_worker: Option<InspectOffloadWorker>,
    /// At most this many items are serialized at a time. While there are fewer, the iterator
    /// keeps polling the stream of items.
    pub max_concurrent_serializations: NonZero<usize>,
}

impl<R> BatchIterator<R>
where
    R: ArchiveAccessorWriter + Send,
{
    /// Creates an iterator that serializes the items of `data` as `config` says and serves them
    /// to `requests` in batches.
    pub fn new<Items, D>(
        data: Items,
        requests: R,
        mode: StreamMode,
        stats: Arc<BatchIteratorConnectionStats>,
        parent_trace_id: ftrace::Id,
        config: BatchIteratorConfig,
    ) -> Result<Self, AccessorError>
    where
        Items: Stream<Item = Data<D>> + Send + 'static,
        D: DiagnosticsData + 'static,
    {
        let BatchIteratorConfig {
            format,
            per_component_byte_limit: per_component_byte_limit_opt,
            offload_worker,
            max_concurrent_serializations,
        } = config;
        let result_stats = Arc::clone(&stats);
        let mut budget_tracker = HashMap::new();
        let retain_data_for_budget = per_component_byte_limit_opt.is_some();

        let truncation_counter = SchemaTruncationCounter::new();
        let stream_owned_counter = Arc::clone(&truncation_counter);

        let data = data
            .map(move |d| {
                let offload_worker = offload_worker.clone();
                async move {
                    let trace_id = ftrace::Id::new();
                    let _trace_guard = ftrace::async_enter!(
                        trace_id,
                        TRACE_CATEGORY,
                        c"BatchIterator::new.serialize",
                        // An async duration cannot have multiple concurrent child async durations
                        // so we include the nonce as metadata to manually determine relationship.
                        "parent_trace_id" => u64::from(parent_trace_id),
                        "trace_id" => u64::from(trace_id),
                        "moniker" => d.moniker.to_string().as_ref()
                    );
                    run_maybe_offloaded(offload_worker, move || {
                        serialize_item(d, format, retain_data_for_budget)
                    })
                    .await
                }
            })
            // Keep polling `data` while items wait for the worker, so that the snapshots that are
            // being read there make progress and don't time out.
            .buffered(max_concurrent_serializations.get())
            .map(move |item| {
                finalize_serialized_item(
                    item,
                    format,
                    per_component_byte_limit_opt,
                    &result_stats,
                    &stream_owned_counter,
                    &mut budget_tracker,
                )
            });

        Self::new_inner(
            new_batcher(data, Arc::clone(&stats), mode),
            requests,
            stats,
            Some(truncation_counter),
            parent_trace_id,
        )
    }

    pub fn new_serving_fxt(
        cursor: FilterCursor,
        requests: R,
        mode: StreamMode,
        stats: Arc<BatchIteratorConnectionStats>,
        parent_trace_id: ftrace::Id,
        performance_config: PerformanceConfig,
        fxt_v2: bool,
    ) -> Result<Self, AccessorError> {
        let data = FxtPacketSerializer::new(
            Arc::clone(&stats),
            performance_config
                .aggregated_content_limit_bytes
                .unwrap_or(FORMATTED_CONTENT_CHUNK_SIZE_TARGET),
            cursor,
            fxt_v2,
        );
        Self::new_inner(
            new_batcher(data, Arc::clone(&stats), mode),
            requests,
            stats,
            None,
            parent_trace_id,
        )
    }

    pub fn new_serving_arrays<D, S>(
        data: S,
        requests: R,
        mode: StreamMode,
        stats: Arc<BatchIteratorConnectionStats>,
        parent_trace_id: ftrace::Id,
    ) -> Result<Self, AccessorError>
    where
        D: Serialize + Send + 'static,
        S: Stream<Item = D> + Send + Unpin + 'static,
    {
        let data = JsonPacketSerializer::new(
            Arc::clone(&stats),
            FORMATTED_CONTENT_CHUNK_SIZE_TARGET,
            data,
        );
        Self::new_inner(
            new_batcher(data, Arc::clone(&stats), mode),
            requests,
            stats,
            None,
            parent_trace_id,
        )
    }

    fn new_inner(
        data: FormattedStream,
        requests: R,
        stats: Arc<BatchIteratorConnectionStats>,
        truncation_counter: Option<Arc<Mutex<SchemaTruncationCounter>>>,
        parent_trace_id: ftrace::Id,
    ) -> Result<Self, AccessorError> {
        stats.open_connection();
        Ok(Self { data, requests, stats, truncation_counter, parent_trace_id })
    }

    pub async fn run(mut self) -> Result<(), AccessorError> {
        self.requests.maybe_respond_ready().await?;
        while self.requests.wait_for_buffer().await.is_ok() {
            self.stats.add_request();
            let start_time = zx::MonotonicInstant::get();
            let trace_id = ftrace::Id::new();
            let _trace_guard = ftrace::async_enter!(
                trace_id,
                TRACE_CATEGORY,
                c"BatchIterator::run.get_send_batch",
                // An async duration cannot have multiple concurrent child async durations
                // so we include the nonce as metadata to manually determine relationship.
                "parent_trace_id" => u64::from(self.parent_trace_id),
                "trace_id" => u64::from(trace_id)
            );
            let batch = {
                let wait_for_close = pin!(self.requests.wait_for_close());
                let next_data = self.data.next();
                match select(next_data, wait_for_close).await {
                    // if we get None back, treat that as a terminal batch with an empty vec
                    Either::Left((batch_option, _)) => batch_option.unwrap_or_default(),
                    // if the client closes the channel, stop waiting and terminate.
                    Either::Right(_) => break,
                }
            };

            // turn errors into epitaphs -- we drop intermediate items if there was an error midway
            let batch = batch.into_iter().collect::<Result<Vec<_>, _>>()?;

            // increment counters
            self.stats.add_response();
            if batch.is_empty() {
                if let Some(truncation_count) = &self.truncation_counter {
                    let unlocked_count = truncation_count.lock();
                    if unlocked_count.total_schemas > 0 {
                        self.stats.global_stats().record_percent_truncated_schemas(
                            ((unlocked_count.truncated_schemas as f32
                                / unlocked_count.total_schemas as f32)
                                * 100.0)
                                .round() as u64,
                        );
                    }
                }
                self.stats.add_terminal();
            }
            self.stats
                .global_stats()
                .record_batch_duration(zx::MonotonicInstant::get() - start_time);
            if self.requests.write(batch).await.is_err() {
                // Peer closed, end the stream.
                break;
            }
        }
        Ok(())
    }
}

impl<R> Drop for BatchIterator<R> {
    fn drop(&mut self) {
        self.stats.close_connection();
    }
}

pub struct PerformanceConfig {
    pub batch_timeout_sec: i64,
    pub aggregated_content_limit_bytes: Option<u64>,
    pub maximum_concurrent_snapshots_per_reader: u64,
}

impl PerformanceConfig {
    pub fn new(
        params: &StreamParameters,
        maximum_concurrent_snapshots_per_reader: u64,
        default_batch_timeout_seconds: BatchRetrievalTimeout,
    ) -> Result<PerformanceConfig, AccessorError> {
        let batch_timeout = match params {
            // If only nested batch retrieval timeout is definitely not set,
            // use the optional outer field.
            StreamParameters {
                batch_retrieval_timeout_seconds,
                performance_configuration: None,
                ..
            }
            | StreamParameters {
                batch_retrieval_timeout_seconds,
                performance_configuration:
                    Some(PerformanceConfiguration { batch_retrieval_timeout_seconds: None, .. }),
                ..
            } => batch_retrieval_timeout_seconds,
            // If the outer field is definitely not set, and the inner field might be,
            // use the inner field.
            StreamParameters {
                batch_retrieval_timeout_seconds: None,
                performance_configuration:
                    Some(PerformanceConfiguration { batch_retrieval_timeout_seconds, .. }),
                ..
            } => batch_retrieval_timeout_seconds,
            // Both the inner and outer fields are set, which is an error.
            _ => return Err(AccessorError::DuplicateBatchTimeout),
        }
        .map(BatchRetrievalTimeout::from_seconds)
        .unwrap_or(default_batch_timeout_seconds);

        let aggregated_content_limit_bytes = match params {
            StreamParameters {
                performance_configuration:
                    Some(PerformanceConfiguration { max_aggregate_content_size_bytes, .. }),
                ..
            } => *max_aggregate_content_size_bytes,
            _ => None,
        };

        Ok(PerformanceConfig {
            batch_timeout_sec: batch_timeout.seconds(),
            aggregated_content_limit_bytes,
            maximum_concurrent_snapshots_per_reader,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::AccessorStats;
    use crate::identity::ComponentIdentity;
    use crate::inspect::container::InspectHandle;
    use crate::inspect::offload::tests::run_with_jobs;
    use crate::logs::shared_buffer::create_ring_buffer;
    use crate::logs::testing::make_message;
    use assert_matches::assert_matches;
    use diagnostics_assertions::assert_data_tree;
    use diagnostics_data::{InspectDataBuilder, Timestamp};
    use diagnostics_hierarchy::hierarchy;
    use fidl_fuchsia_diagnostics::{ArchiveAccessorMarker, BatchIteratorMarker};
    use fuchsia_inspect::{Inspector, Node};
    use futures::channel::mpsc;
    use inspect_runtime::{TreeServerSendPreference, service};
    use std::task::Poll;
    use test_case::test_case;

    #[fuchsia::test]
    async fn logs_only_accept_basic_component_selectors() {
        let scope = fasync::Scope::new();
        let (accessor, stream) =
            fidl::endpoints::create_proxy_and_stream::<ArchiveAccessorMarker>();
        let pipeline = Arc::new(Pipeline::for_test(None));
        let inspector = Inspector::default();
        let log_repo = LogsRepository::new(
            create_ring_buffer(1_000_000),
            std::iter::empty(),
            inspector.root(),
            scope.new_child(),
        );
        let inspect_repo =
            Arc::new(InspectRepository::new(vec![Arc::downgrade(&pipeline)], scope.new_child()));
        let server = ArchiveAccessorServer::new(
            inspect_repo,
            log_repo,
            4,
            BatchRetrievalTimeout::max(),
            scope.new_child(),
        );
        server.spawn_server(pipeline, stream);

        // A selector of the form `component:node/path:property` is rejected.
        let (batch_iterator, server_end) = fidl::endpoints::create_proxy::<BatchIteratorMarker>();
        assert!(
            accessor
                .r#stream_diagnostics(
                    &StreamParameters {
                        data_type: Some(DataType::Logs),
                        stream_mode: Some(StreamMode::SnapshotThenSubscribe),
                        format: Some(Format::Json),
                        client_selector_configuration: Some(
                            ClientSelectorConfiguration::Selectors(vec![
                                SelectorArgument::RawSelector("foo:root/bar:baz".to_string()),
                            ])
                        ),
                        ..Default::default()
                    },
                    server_end
                )
                .is_ok()
        );
        assert_matches!(
            batch_iterator.get_next().await,
            Err(fidl::Error::ClientChannelClosed { epitaph, .. })
                if epitaph == zx_status::Status::INVALID_ARGS
        );

        // A selector of the form `component:root` is accepted.
        let (batch_iterator, server_end) = fidl::endpoints::create_proxy::<BatchIteratorMarker>();
        assert!(
            accessor
                .r#stream_diagnostics(
                    &StreamParameters {
                        data_type: Some(DataType::Logs),
                        stream_mode: Some(StreamMode::Snapshot),
                        format: Some(Format::Json),
                        client_selector_configuration: Some(
                            ClientSelectorConfiguration::Selectors(vec![
                                SelectorArgument::RawSelector("foo:root".to_string()),
                            ])
                        ),
                        ..Default::default()
                    },
                    server_end
                )
                .is_ok()
        );

        assert!(batch_iterator.get_next().await.is_ok());
    }

    #[fuchsia::test]
    async fn accessor_skips_invalid_selectors() {
        let scope = fasync::Scope::new();
        let (accessor, stream) =
            fidl::endpoints::create_proxy_and_stream::<ArchiveAccessorMarker>();
        let pipeline = Arc::new(Pipeline::for_test(None));
        let inspector = Inspector::default();
        let log_repo = LogsRepository::new(
            create_ring_buffer(1_000_000),
            std::iter::empty(),
            inspector.root(),
            scope.new_child(),
        );
        let inspect_repo =
            Arc::new(InspectRepository::new(vec![Arc::downgrade(&pipeline)], scope.new_child()));
        let server = Arc::new(ArchiveAccessorServer::new(
            inspect_repo,
            log_repo,
            4,
            BatchRetrievalTimeout::max(),
            scope.new_child(),
        ));
        server.spawn_server(pipeline, stream);

        // A selector of the form `component:node/path:property` is rejected.
        let (batch_iterator, server_end) = fidl::endpoints::create_proxy::<BatchIteratorMarker>();

        assert!(
            accessor
                .r#stream_diagnostics(
                    &StreamParameters {
                        data_type: Some(DataType::Inspect),
                        stream_mode: Some(StreamMode::Snapshot),
                        format: Some(Format::Json),
                        client_selector_configuration: Some(
                            ClientSelectorConfiguration::Selectors(vec![
                                SelectorArgument::RawSelector("invalid".to_string()),
                                SelectorArgument::RawSelector("valid:root".to_string()),
                            ])
                        ),
                        ..Default::default()
                    },
                    server_end
                )
                .is_ok()
        );

        // The batch iterator proxy should remain valid and providing responses regardless of the
        // invalid selectors that were given.
        assert!(batch_iterator.get_next().await.is_ok());
    }

    #[fuchsia::test]
    async fn buffered_iterator_handles_two_consecutive_buffer_waits() {
        let (client, server) = fidl::endpoints::create_proxy_and_stream::<BatchIteratorMarker>();
        let _fut = client.get_next();
        let mut server = server.peekable();
        assert_matches!(server.wait_for_buffer().await, Ok(()));
        assert_matches!(server.wait_for_buffer().await, Ok(()));
    }

    #[fuchsia::test]
    async fn buffered_iterator_handles_peer_closed() {
        let (client, server) = fidl::endpoints::create_proxy_and_stream::<BatchIteratorMarker>();
        let mut server = server.peekable();
        drop(client);
        assert_matches!(
            server
                .write(vec![FormattedContent::Json(Buffer {
                    size: 1,
                    vmo: zx::Vmo::create(1).unwrap(),
                })])
                .await,
            Err(IteratorError::PeerClosed)
        );
    }

    #[fuchsia::test]
    fn socket_writer_handles_json() {
        let vmo = zx::Vmo::create(1).unwrap();
        vmo.write(&[5u8], 0).unwrap();
        let koid = vmo.koid().unwrap();
        let text = FormattedContent::Json(Buffer { size: 1, vmo });
        let result = get_buffer_from_formatted_content(text).unwrap();
        assert_eq!(result.size, 1);
        assert_eq!(result.vmo.koid().unwrap(), koid);
        let mut buffer = [0];
        result.vmo.read(&mut buffer, 0).unwrap();
        assert_eq!(buffer[0], 5);
    }

    #[fuchsia::test]
    fn socket_writer_does_not_handle_cbor() {
        let vmo = zx::Vmo::create(1).unwrap();
        vmo.write(&[5u8], 0).unwrap();
        let text = FormattedContent::Cbor(vmo);
        let result = get_buffer_from_formatted_content(text);
        assert_matches!(result, Err(AccessorError::UnsupportedFormat));
    }

    #[fuchsia::test]
    async fn socket_writer_handles_closed_socket() {
        let (local, remote) = zx::Socket::create_stream();
        drop(local);
        let mut remote = fuchsia_async::Socket::from_socket(remote);
        {
            let result = ArchiveAccessorWriter::write(
                &mut remote,
                vec![FormattedContent::Json(Buffer { size: 1, vmo: zx::Vmo::create(1).unwrap() })],
            )
            .await;
            assert_matches!(result, Ok(()));
        }
        remote.wait_for_close().await;
    }

    #[fuchsia::test]
    fn batch_iterator_terminates_on_client_disconnect() {
        let mut executor = fasync::TestExecutor::new();
        let (batch_iterator_proxy, stream) =
            fidl::endpoints::create_proxy_and_stream::<BatchIteratorMarker>();
        // Create a batch iterator that uses a hung stream to serve logs.
        let batch_iterator = BatchIterator::new(
            futures::stream::pending::<diagnostics_data::Data<diagnostics_data::Logs>>(),
            stream.peekable(),
            StreamMode::Subscribe,
            Arc::new(AccessorStats::new(Node::default()).new_inspect_batch_iterator()),
            ftrace::Id::new(),
            BatchIteratorConfig {
                format: Format::Json,
                per_component_byte_limit: None,
                offload_worker: None,
                max_concurrent_serializations: NonZero::<usize>::MIN,
            },
        )
        .expect("create batch iterator");

        let mut batch_iterator_fut = batch_iterator.run().boxed();
        assert!(executor.run_until_stalled(&mut batch_iterator_fut).is_pending());

        // After sending a request, the request should be unfulfilled.
        let mut iterator_request_fut = batch_iterator_proxy.get_next();
        assert!(executor.run_until_stalled(&mut iterator_request_fut).is_pending());
        assert!(executor.run_until_stalled(&mut batch_iterator_fut).is_pending());
        assert!(executor.run_until_stalled(&mut iterator_request_fut).is_pending());

        // After closing the client end of the channel, the server should terminate and release
        // resources.
        drop(iterator_request_fut);
        drop(batch_iterator_proxy);
        assert_matches!(executor.run_singlethreaded(&mut batch_iterator_fut), Ok(()));
    }

    #[fuchsia::test]
    async fn batch_iterator_on_ready_is_called() {
        let scope = fasync::Scope::new();
        let (accessor, stream) =
            fidl::endpoints::create_proxy_and_stream::<ArchiveAccessorMarker>();
        let pipeline = Arc::new(Pipeline::for_test(None));
        let inspector = Inspector::default();
        let log_repo = LogsRepository::new(
            create_ring_buffer(1_000_000),
            std::iter::empty(),
            inspector.root(),
            scope.new_child(),
        );
        let inspect_repo =
            Arc::new(InspectRepository::new(vec![Arc::downgrade(&pipeline)], scope.new_child()));
        let server = ArchiveAccessorServer::new(
            inspect_repo,
            log_repo,
            4,
            BatchRetrievalTimeout::max(),
            scope.new_child(),
        );
        server.spawn_server(pipeline, stream);

        // A selector of the form `component:node/path:property` is rejected.
        let (batch_iterator, server_end) = fidl::endpoints::create_proxy::<BatchIteratorMarker>();
        assert!(
            accessor
                .r#stream_diagnostics(
                    &StreamParameters {
                        data_type: Some(DataType::Logs),
                        stream_mode: Some(StreamMode::Subscribe),
                        format: Some(Format::Json),
                        client_selector_configuration: Some(
                            ClientSelectorConfiguration::SelectAll(true)
                        ),
                        ..Default::default()
                    },
                    server_end
                )
                .is_ok()
        );

        // We receive a response for WaitForReady
        assert!(batch_iterator.wait_for_ready().await.is_ok());
    }

    #[fuchsia::test]
    async fn accessor_logs_with_manifest_reused_tag() {
        use crate::identity::ComponentIdentity;
        use crate::logs::shared_buffer::create_ring_buffer;
        use crate::logs::testing::make_message;
        use diagnostics_log_encoding::parse::parse_record;
        use diagnostics_log_encoding::{LOG_CONTROL_BIT, Value};
        use moniker::ExtendedMoniker;
        use zerocopy::FromBytes;

        let scope = fasync::Scope::new();
        // Use a small buffer to facilitate rolling out logs.
        let repo = LogsRepository::new(
            create_ring_buffer(65536),
            std::iter::empty(),
            &Default::default(),
            scope.new_child(),
        );

        let proxy_scope = scope.new_child();
        let (accessor, stream) =
            fidl::endpoints::create_proxy_and_stream::<ArchiveAccessorMarker>();
        let pipeline = Arc::new(Pipeline::for_test(None));
        let _inspector = fuchsia_inspect::Inspector::default();
        let inspect_repo = Arc::new(InspectRepository::new(
            vec![Arc::downgrade(&pipeline)],
            proxy_scope.new_child(),
        ));
        let server = ArchiveAccessorServer::new(
            inspect_repo,
            Arc::clone(&repo),
            4,
            BatchRetrievalTimeout::max(),
            proxy_scope,
        );
        server.spawn_server(pipeline, stream);

        let (batch_iterator, server_end) = fidl::endpoints::create_proxy::<BatchIteratorMarker>();

        // Connect with subscribe_to_manifest = true
        assert!(
            accessor
                .r#stream_diagnostics(
                    &StreamParameters {
                        data_type: Some(DataType::Logs),
                        stream_mode: Some(StreamMode::SnapshotThenSubscribe),
                        format: Some(Format::Fxt),
                        client_selector_configuration: Some(
                            ClientSelectorConfiguration::SelectAll(true)
                        ),
                        ..Default::default()
                    },
                    server_end
                )
                .is_ok()
        );

        // 1. Setup Identity A
        let identity_a = Arc::new(ComponentIdentity::new(
            ExtendedMoniker::parse_str("./foo").unwrap(),
            "fuchsia-pkg://foo",
        ));
        let container_a = repo.get_log_container(Arc::clone(&identity_a));
        let tag_a = container_a.buffer().iob_tag();

        // 2. Ingest A
        container_a.ingest_message(make_message("msg_a", None, zx::BootInstant::from_nanos(1)));

        // Helper to read all records from current VMO format stream
        async fn get_next_vmo_records(
            iterator: &fidl_fuchsia_diagnostics::BatchIteratorProxy,
        ) -> Vec<(diagnostics_log_encoding::Header, diagnostics_log_encoding::Record<'static>)>
        {
            let batch = iterator.get_next().await.unwrap().unwrap();
            let mut records = vec![];
            for content in batch {
                if let FormattedContent::Fxt(vmo) = content {
                    let size = vmo.get_content_size().unwrap();
                    let mut buf = vec![0u8; size as usize];
                    vmo.read(&mut buf, 0).expect("vmo read");
                    let mut current_slice = buf.as_slice();

                    // We need actual length from VMO properties or parse_record error
                    while !current_slice.is_empty() {
                        if let Ok((record, remaining)) = parse_record(current_slice) {
                            let header = diagnostics_log_encoding::Header::read_from_bytes(
                                &current_slice[..8],
                            )
                            .unwrap();
                            records.push((header, record.into_owned()));
                            current_slice = remaining;
                        } else {
                            break; // Completed or buffer end
                        }
                    }
                }
            }
            records
        }

        // 3. Read Manifest A and Log A from proxy output
        let records = get_next_vmo_records(&batch_iterator).await;
        assert!(records.len() >= 2);

        let manifest_a = &records[0].1;
        assert_eq!(manifest_a.arguments[0].value(), Value::Text("foo".into()));

        let _log_a = &records[1].1;
        // In full stream via BatchIterator, index 2 usually holds message text if mapped.
        // For fxt, the data should just have Arguments appended?
        // Let's verify "msg_a" is contained.
        assert!(records.iter().any(|(_, r)| {
            r.arguments
                .iter()
                .any(|a| a.name() == "message" && a.value() == Value::Text("msg_a".into()))
        }));

        // 4. Mark A inactive and release
        container_a.mark_stopped();
        drop(container_a);

        // 5. Force rollout A by ingesting filler logs
        let identity_filler = Arc::new(ComponentIdentity::new(
            ExtendedMoniker::parse_str("./filler").unwrap(),
            "fuchsia-pkg://filler",
        ));
        let container_filler = repo.get_log_container(Arc::clone(&identity_filler));

        let identity_b = Arc::new(ComponentIdentity::new(
            ExtendedMoniker::parse_str("./bar").unwrap(),
            "fuchsia-pkg://bar",
        ));

        let mut container_b;
        loop {
            // Ingest filler
            container_filler.ingest_message(make_message(
                "fill",
                None,
                zx::BootInstant::from_nanos(1),
            ));

            // Try to allocate B
            container_b = repo.get_log_container(Arc::clone(&identity_b));
            if container_b.buffer().iob_tag() == tag_a {
                break;
            }

            // Failed to reuse, clean up B
            container_b.mark_stopped();
            drop(container_b);

            // Yield to let cleanup tasks run
            fasync::Timer::new(std::time::Duration::from_millis(10)).await;
        }

        // 6. Ingest B
        container_b.ingest_message(make_message("msg_b", None, zx::BootInstant::from_nanos(2)));

        // 7. Read Manifest B + Log B
        let mut manifest_b_found = false;
        let mut log_b_found = false;

        'outer: loop {
            let records = get_next_vmo_records(&batch_iterator).await;
            for (h, r) in records {
                // Is it Manifest B?
                if (h.tag() & LOG_CONTROL_BIT) != 0 {
                    if r.arguments
                        .first()
                        .map(|a| a.name() == "moniker" && a.value() == Value::Text("bar".into()))
                        .unwrap_or(false)
                    {
                        manifest_b_found = true;
                    }
                } else {
                    // Is it Log B?
                    if r.arguments
                        .iter()
                        .any(|a| a.name() == "message" && a.value() == Value::Text("msg_b".into()))
                    {
                        log_b_found = true;
                    }
                }

                if manifest_b_found && log_b_found {
                    break 'outer;
                }
            }
        }

        assert!(manifest_b_found, "Manifest B must be emitted on tag reuse");
        assert!(log_b_found, "Log B must be emitted");
    }

    #[fuchsia::test]
    fn test_get_buffer_from_formatted_content_fxt() {
        let vmo = zx::Vmo::create(100).unwrap();
        vmo.set_content_size(&50).unwrap();
        let content = fidl_fuchsia_diagnostics::FormattedContent::Fxt(vmo);
        let buffer = get_buffer_from_formatted_content(content).unwrap();
        assert_eq!(buffer.size, 50);
    }

    #[fuchsia::test]
    async fn pipeline_denies_log_access() {
        use crate::identity::ComponentIdentity;
        use crate::logs::testing::make_message;
        use moniker::ExtendedMoniker;
        use selectors::VerboseError;

        let scope = fasync::Scope::new();
        let inspector = Inspector::default();
        let log_repo = LogsRepository::new(
            create_ring_buffer(1_000_000),
            std::iter::empty(),
            inspector.root(),
            scope.new_child(),
        );

        let secret_identity = Arc::new(ComponentIdentity::new(
            ExtendedMoniker::parse_str("secret_component").unwrap(),
            "fuchsia-pkg://fuchsia.com/secret#meta/secret.cm",
        ));
        let log_container = log_repo.get_log_container(secret_identity);
        log_container.ingest_message(make_message(
            "SENSITIVE_SECRET_TOKEN_12345",
            None,
            zx::BootInstant::from_nanos(100),
        ));

        let allowed_selector =
            selectors::parse_selector::<VerboseError>("allowed_component:root:my_prop").unwrap();
        let restricted_pipeline = Arc::new(Pipeline::for_test(Some(vec![allowed_selector])));
        let logs_pipeline = Arc::new(Pipeline::logs_only_for_test());
        let all_pipeline = Arc::new(Pipeline::for_test(None));
        let inspect_repo = Arc::new(InspectRepository::new(
            vec![Arc::downgrade(&restricted_pipeline), Arc::downgrade(&all_pipeline)],
            scope.new_child(),
        ));

        let performance_defaults = AccessorPerformanceDefaults {
            maximum_concurrent_snapshots_per_reader: 4,
            default_batch_timeout_seconds: BatchRetrievalTimeout::max(),
        };

        // Directly verify that `ArchiveAccessorServer::spawn` returns `LogsNotSupported` and
        // `InspectNotSupported` before `spawn_server` maps them to `Status::INVALID_ARGS` epitaphs.
        let (_batch_iterator, stream) =
            fidl::endpoints::create_proxy_and_stream::<BatchIteratorMarker>();
        assert_matches!(
            ArchiveAccessorServer::spawn(
                Arc::clone(&restricted_pipeline),
                Arc::clone(&inspect_repo),
                Arc::clone(&log_repo),
                stream.peekable(),
                StreamParameters {
                    data_type: Some(DataType::Logs),
                    stream_mode: Some(StreamMode::Snapshot),
                    format: Some(Format::Json),
                    client_selector_configuration: Some(ClientSelectorConfiguration::SelectAll(
                        true
                    )),
                    ..Default::default()
                },
                performance_defaults,
                InspectOffloadWorker::default(),
            )
            .await,
            Err(AccessorError::LogsNotSupported)
        );

        let (_batch_iterator, stream) =
            fidl::endpoints::create_proxy_and_stream::<BatchIteratorMarker>();
        assert_matches!(
            ArchiveAccessorServer::spawn(
                Arc::clone(&restricted_pipeline),
                Arc::clone(&inspect_repo),
                Arc::clone(&log_repo),
                stream.peekable(),
                StreamParameters {
                    data_type: Some(DataType::Logs),
                    stream_mode: Some(StreamMode::Snapshot),
                    format: Some(Format::Json),
                    client_selector_configuration: Some(ClientSelectorConfiguration::Selectors(
                        vec![SelectorArgument::RawSelector("allowed_component:root".to_string())]
                    )),
                    ..Default::default()
                },
                performance_defaults,
                InspectOffloadWorker::default(),
            )
            .await,
            Err(AccessorError::LogsNotSupported)
        );

        let (_batch_iterator, stream) =
            fidl::endpoints::create_proxy_and_stream::<BatchIteratorMarker>();
        assert_matches!(
            ArchiveAccessorServer::spawn(
                Arc::clone(&logs_pipeline),
                Arc::clone(&inspect_repo),
                Arc::clone(&log_repo),
                stream.peekable(),
                StreamParameters {
                    data_type: Some(DataType::Inspect),
                    stream_mode: Some(StreamMode::Snapshot),
                    format: Some(Format::Json),
                    client_selector_configuration: Some(ClientSelectorConfiguration::SelectAll(
                        true
                    )),
                    ..Default::default()
                },
                performance_defaults,
                InspectOffloadWorker::default(),
            )
            .await,
            Err(AccessorError::InspectNotSupported)
        );

        let server = ArchiveAccessorServer::new(
            inspect_repo,
            log_repo,
            4,
            BatchRetrievalTimeout::max(),
            scope.new_child(),
        );

        // 1. Restricted pipeline must deny log access (both SelectAll and explicit selectors).
        let (pipeline_accessor, pipeline_stream) =
            fidl::endpoints::create_proxy_and_stream::<ArchiveAccessorMarker>();
        server.spawn_server(restricted_pipeline, pipeline_stream);

        let (batch_iterator, server_end) = fidl::endpoints::create_proxy::<BatchIteratorMarker>();
        assert!(
            pipeline_accessor
                .r#stream_diagnostics(
                    &StreamParameters {
                        data_type: Some(DataType::Logs),
                        stream_mode: Some(StreamMode::Snapshot),
                        format: Some(Format::Json),
                        client_selector_configuration: Some(
                            ClientSelectorConfiguration::SelectAll(true)
                        ),
                        ..Default::default()
                    },
                    server_end
                )
                .is_ok()
        );
        assert_matches!(
            batch_iterator.get_next().await,
            Err(fidl::Error::ClientChannelClosed { epitaph, .. })
                if epitaph == zx_status::Status::INVALID_ARGS
        );

        let (batch_iterator, server_end) = fidl::endpoints::create_proxy::<BatchIteratorMarker>();
        assert!(
            pipeline_accessor
                .r#stream_diagnostics(
                    &StreamParameters {
                        data_type: Some(DataType::Logs),
                        stream_mode: Some(StreamMode::Snapshot),
                        format: Some(Format::Json),
                        client_selector_configuration: Some(
                            ClientSelectorConfiguration::Selectors(vec![
                                SelectorArgument::RawSelector("allowed_component:root".to_string()),
                            ])
                        ),
                        ..Default::default()
                    },
                    server_end
                )
                .is_ok()
        );
        assert_matches!(
            batch_iterator.get_next().await,
            Err(fidl::Error::ClientChannelClosed { epitaph, .. })
                if epitaph == zx_status::Status::INVALID_ARGS
        );

        // 2. Logs-only pipeline (ArchiveAccessor.logs) must allow log access and deny inspect access.
        let (logs_accessor, logs_stream) =
            fidl::endpoints::create_proxy_and_stream::<ArchiveAccessorMarker>();
        server.spawn_server(logs_pipeline, logs_stream);

        let (batch_iterator, server_end) = fidl::endpoints::create_proxy::<BatchIteratorMarker>();
        assert!(
            logs_accessor
                .r#stream_diagnostics(
                    &StreamParameters {
                        data_type: Some(DataType::Logs),
                        stream_mode: Some(StreamMode::Snapshot),
                        format: Some(Format::Json),
                        client_selector_configuration: Some(
                            ClientSelectorConfiguration::SelectAll(true)
                        ),
                        ..Default::default()
                    },
                    server_end
                )
                .is_ok()
        );
        let batch = batch_iterator.get_next().await.expect("get_next fidl").expect("get_next ok");
        assert!(!batch.is_empty());

        let (batch_iterator, server_end) = fidl::endpoints::create_proxy::<BatchIteratorMarker>();
        assert!(
            logs_accessor
                .r#stream_diagnostics(
                    &StreamParameters {
                        data_type: Some(DataType::Inspect),
                        stream_mode: Some(StreamMode::Snapshot),
                        format: Some(Format::Json),
                        client_selector_configuration: Some(
                            ClientSelectorConfiguration::SelectAll(true)
                        ),
                        ..Default::default()
                    },
                    server_end
                )
                .is_ok()
        );
        assert_matches!(
            batch_iterator.get_next().await,
            Err(fidl::Error::ClientChannelClosed { epitaph, .. })
                if epitaph == zx_status::Status::INVALID_ARGS
        );

        // 3. Regular ArchiveAccessor ("all" pipeline) must still allow log access.
        let (all_accessor, all_stream) =
            fidl::endpoints::create_proxy_and_stream::<ArchiveAccessorMarker>();
        server.spawn_server(all_pipeline, all_stream);

        let (batch_iterator, server_end) = fidl::endpoints::create_proxy::<BatchIteratorMarker>();
        assert!(
            all_accessor
                .r#stream_diagnostics(
                    &StreamParameters {
                        data_type: Some(DataType::Logs),
                        stream_mode: Some(StreamMode::Snapshot),
                        format: Some(Format::Json),
                        client_selector_configuration: Some(
                            ClientSelectorConfiguration::SelectAll(true)
                        ),
                        ..Default::default()
                    },
                    server_end
                )
                .is_ok()
        );
        let batch = batch_iterator.get_next().await.expect("get_next fidl").expect("get_next ok");
        assert!(!batch.is_empty());
    }

    #[test_case(0, 150, 100
        => BudgetExceeded { component_budget: 100, remaining_budget: 100, schema_size: 150 };
        "first schema larger than the budget")]
    #[test_case(0, 42, 0
        => BudgetExceeded { component_budget: 0, remaining_budget: 0, schema_size: 42 };
        "budget of zero bytes")]
    #[test_case(100, 1, 100
        => BudgetExceeded { component_budget: 100, remaining_budget: 0, schema_size: 1 };
        "budget used up")]
    #[test_case(60, 50, 100
        => BudgetExceeded { component_budget: 100, remaining_budget: 40, schema_size: 50 };
        "schema larger than what is left")]
    #[fuchsia::test(add_test_attr = false)]
    fn maybe_update_budget_exceeded(used: usize, size: usize, limit: usize) -> BudgetExceeded {
        let moniker = ExtendedMoniker::parse_str("./c").unwrap();
        let mut budget_map = HashMap::from([(moniker.clone(), used)]);
        let err = maybe_update_budget(&mut budget_map, &moniker, size, limit).unwrap_err();
        // A dropped schema does not use any budget.
        assert_eq!(budget_map.get(&moniker), Some(&used));
        err
    }

    #[fuchsia::test]
    fn maybe_update_budget_counts_schemas_that_fit() {
        let moniker = ExtendedMoniker::parse_str("./c").unwrap();
        let mut budget_map = HashMap::new();

        assert_eq!(maybe_update_budget(&mut budget_map, &moniker, 60, 100), Ok(()));
        assert_eq!(budget_map.get(&moniker), Some(&60));

        // The 50 bytes that are dropped here are not counted, so a schema of the 40 bytes that
        // are left still fits, and uses the budget up exactly.
        assert_matches!(maybe_update_budget(&mut budget_map, &moniker, 50, 100), Err(_));
        assert_eq!(maybe_update_budget(&mut budget_map, &moniker, 40, 100), Ok(()));
        assert_eq!(budget_map.get(&moniker), Some(&100));
    }

    #[fuchsia::test]
    fn budget_exceeded_display() {
        // Nothing of the budget was used, so the remaining bytes are left out.
        assert_eq!(
            BudgetExceeded { component_budget: 100, remaining_budget: 100, schema_size: 150 }
                .to_string(),
            "Schema failed to fit component budget. Component budget: 100 bytes, \
             schema size: 150 bytes, exceeded by: 50 bytes."
        );
        // The schema is smaller than the whole budget (50 < 100) but larger than what was left
        // (40). It exceeds by 10 bytes, not by 0.
        assert_eq!(
            BudgetExceeded { component_budget: 100, remaining_budget: 40, schema_size: 50 }
                .to_string(),
            "Schema failed to fit component budget. Component budget: 100 bytes \
             (40 bytes remaining), schema size: 50 bytes, exceeded by: 10 bytes."
        );
    }

    fn deserialize_inspect(
        content: FormattedContent,
        format: Format,
    ) -> Data<diagnostics_data::Inspect> {
        match (format, content) {
            (Format::Json, FormattedContent::Json(buffer)) => {
                let mut bytes = vec![0u8; buffer.size as usize];
                buffer.vmo.read(&mut bytes, 0).expect("read json vmo");
                serde_json::from_slice(&bytes).expect("deserialize json")
            }
            (Format::Cbor, FormattedContent::Cbor(vmo)) => {
                let size = vmo.get_content_size().expect("cbor content size");
                let mut bytes = vec![0u8; size as usize];
                vmo.read(&mut bytes, 0).expect("read cbor vmo");
                ciborium::from_reader(bytes.as_slice()).expect("deserialize cbor")
            }
            other => panic!("unexpected format/content pair: {other:?}"),
        }
    }

    /// Serves `data` through a [`BatchIterator`] that gives every component `budget` bytes and
    /// returns everything that a client reads from it.
    async fn read_inspect_with_budget(
        data: Vec<Data<diagnostics_data::Inspect>>,
        budget: usize,
        format: Format,
    ) -> Vec<Data<diagnostics_data::Inspect>> {
        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<BatchIteratorMarker>();
        let iterator = BatchIterator::new(
            futures::stream::iter(data),
            stream.peekable(),
            StreamMode::Snapshot,
            Arc::new(AccessorStats::new(Node::default()).new_inspect_batch_iterator()),
            ftrace::Id::new(),
            BatchIteratorConfig {
                format,
                per_component_byte_limit: Some(budget),
                offload_worker: None,
                max_concurrent_serializations: NonZero::<usize>::MIN,
            },
        )
        .expect("create batch iterator");
        let task = fasync::Task::spawn(async move {
            iterator.run().await.expect("run batch iterator");
        });

        let mut results = vec![];
        loop {
            let batch = proxy.get_next().await.expect("fidl").expect("batch");
            if batch.is_empty() {
                break;
            }
            for entry in batch {
                results.push(deserialize_inspect(entry, format));
            }
        }
        // The iterator only stops serving once the client closes the channel.
        drop(proxy);
        task.await;
        results
    }

    #[test_case(Format::Json ; "json")]
    #[test_case(Format::Cbor ; "cbor")]
    #[fuchsia::test]
    async fn batch_iterator_truncation_includes_budget_info(format: Format) {
        use diagnostics_data::{InspectDataBuilder, InspectError, Timestamp};
        use diagnostics_hierarchy::hierarchy;

        // Returns the Inspect data of a component and its serialized size.
        let make = |moniker: &str, timestamp: i64, hierarchy| {
            let data = InspectDataBuilder::new(
                ExtendedMoniker::parse_str(moniker).unwrap(),
                "fuchsia-pkg://test",
                Timestamp::from_nanos(timestamp),
            )
            .with_hierarchy(hierarchy)
            .build();
            let size =
                SerializedVmo::serialize(&data, DataType::Inspect, format).unwrap().size as usize;
            (data, size)
        };
        let (single_data, single_size) =
            make("./single", 100, hierarchy! { root: { key: "value" } });
        let (multi_first, multi_first_size) = make("./multi", 200, hierarchy! { root: { a: "1" } });
        let (multi_second, multi_second_size) =
            make("./multi", 300, hierarchy! { root: { b: "value_exceeding_remaining_budget" } });

        // First verify a single-schema component exceeding its per-component budget.
        let single_budget = 10usize;
        assert!(single_size > single_budget);

        let single_results =
            read_inspect_with_budget(vec![single_data], single_budget, format).await;
        assert_eq!(single_results.len(), 1);
        let parsed = &single_results[0];
        assert_eq!(parsed.payload, None);
        assert_eq!(
            parsed.metadata.errors,
            Some(vec![InspectError {
                message: BudgetExceeded {
                    component_budget: single_budget,
                    remaining_budget: single_budget,
                    schema_size: single_size,
                }
                .to_string(),
            }])
        );

        // Now verify a multi-schema component where the first fits and the second exceeds
        // what the first one left.
        let remaining_after_first = 5usize;
        let multi_budget = multi_first_size + remaining_after_first;
        assert!(multi_second_size > remaining_after_first);

        let results =
            read_inspect_with_budget(vec![multi_first, multi_second], multi_budget, format).await;
        assert_eq!(results.len(), 2);
        assert!(results[0].payload.is_some());
        assert_eq!(results[0].metadata.errors, None);
        assert_eq!(results[1].payload, None);
        assert_eq!(
            results[1].metadata.errors,
            Some(vec![InspectError {
                message: BudgetExceeded {
                    component_budget: multi_budget,
                    remaining_budget: remaining_after_first,
                    schema_size: multi_second_size,
                }
                .to_string(),
            }])
        );
    }

    #[fuchsia::test]
    fn batch_iterator_inline_completes_under_run_until_stalled() {
        let mut executor = fasync::TestExecutor::new();
        let data = InspectDataBuilder::new(
            ExtendedMoniker::parse_str("./inline").unwrap(),
            "fuchsia-pkg://test",
            Timestamp::from_nanos(1),
        )
        .with_hierarchy(hierarchy! { root: { key: "value" } })
        .build();
        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<BatchIteratorMarker>();
        let iterator = BatchIterator::new(
            futures::stream::iter([data]),
            stream.peekable(),
            StreamMode::Snapshot,
            Arc::new(AccessorStats::new(Node::default()).new_inspect_batch_iterator()),
            ftrace::Id::new(),
            BatchIteratorConfig {
                format: Format::Json,
                per_component_byte_limit: None,
                offload_worker: None,
                max_concurrent_serializations: NonZero::<usize>::MIN,
            },
        )
        .expect("create batch iterator");
        let mut server_fut = iterator.run().boxed();

        let mut first_fut = proxy.get_next();
        assert!(executor.run_until_stalled(&mut server_fut).is_pending());
        let first_batch = match executor.run_until_stalled(&mut first_fut) {
            Poll::Ready(Ok(Ok(batch))) => batch,
            other => panic!("expected inline batch, got {other:?}"),
        };
        assert_eq!(first_batch.len(), 1);
        drop(first_fut);

        let mut terminal_fut = proxy.get_next();
        assert!(executor.run_until_stalled(&mut server_fut).is_pending());
        assert_matches!(
            executor.run_until_stalled(&mut terminal_fut),
            Poll::Ready(Ok(Ok(batch))) if batch.is_empty()
        );
        drop(terminal_fut);

        drop(proxy);
        assert_matches!(executor.run_until_stalled(&mut server_fut), Poll::Ready(Ok(())));
    }

    #[fuchsia::test]
    fn batch_iterator_with_offload_serializes_as_worker_jobs() {
        let mut executor = fasync::TestExecutor::new();
        let (worker, jobs) = InspectOffloadWorker::manual();

        let make_data = |moniker: &str, value: &str| {
            InspectDataBuilder::new(
                ExtendedMoniker::parse_str(moniker).unwrap(),
                "fuchsia-pkg://test",
                Timestamp::from_nanos(1),
            )
            .with_hierarchy(hierarchy! { root: { key: value } })
            .build()
        };

        let (proxy1, stream1) = fidl::endpoints::create_proxy_and_stream::<BatchIteratorMarker>();
        let iter1 = BatchIterator::new(
            futures::stream::iter([make_data("./one", "value_exceeding_budget")]),
            stream1.peekable(),
            StreamMode::Snapshot,
            Arc::new(AccessorStats::new(Node::default()).new_inspect_batch_iterator()),
            ftrace::Id::new(),
            BatchIteratorConfig {
                format: Format::Json,
                per_component_byte_limit: Some(10),
                offload_worker: Some(worker.clone()),
                max_concurrent_serializations: NonZero::new(4).unwrap(),
            },
        )
        .expect("create iterator 1");
        let mut task1 = fasync::Task::spawn(async move { iter1.run().await.unwrap() });

        let (proxy2, stream2) = fidl::endpoints::create_proxy_and_stream::<BatchIteratorMarker>();
        let iter2 = BatchIterator::new(
            futures::stream::iter([make_data("./two", "ok")]),
            stream2.peekable(),
            StreamMode::Snapshot,
            Arc::new(AccessorStats::new(Node::default()).new_inspect_batch_iterator()),
            ftrace::Id::new(),
            BatchIteratorConfig {
                format: Format::Json,
                per_component_byte_limit: None,
                offload_worker: Some(worker),
                max_concurrent_serializations: NonZero::new(4).unwrap(),
            },
        )
        .expect("create iterator 2");
        let mut task2 = fasync::Task::spawn(async move { iter2.run().await.unwrap() });

        // Each iterator has one item to serialize, and queues one job for it.
        let mut next1 = proxy1.get_next();
        let mut next2 = proxy2.get_next();
        assert!(executor.run_until_stalled(&mut next1).is_pending());
        assert!(executor.run_until_stalled(&mut next2).is_pending());

        let (batch1, jobs_run1) = run_with_jobs(&mut executor, &jobs, &mut next1);
        drop(next1);
        let batch1 = batch1.expect("fidl 1").expect("batch 1");
        assert_eq!(batch1.len(), 1);
        let parsed1 = deserialize_inspect(batch1.into_iter().next().unwrap(), Format::Json);
        assert_eq!(parsed1.payload, None);
        assert!(parsed1.metadata.errors.is_some());

        let (batch2, jobs_run2) = run_with_jobs(&mut executor, &jobs, &mut next2);
        drop(next2);
        let batch2 = batch2.expect("fidl 2").expect("batch 2");
        assert_eq!(batch2.len(), 1);
        let parsed2 = deserialize_inspect(batch2.into_iter().next().unwrap(), Format::Json);
        assert!(parsed2.payload.is_some());

        // One job per item, and none for the empty batch that ends each stream.
        assert_eq!(jobs_run1 + jobs_run2, 2);
        for proxy in [proxy1, proxy2] {
            let (end, jobs_run) = run_with_jobs(&mut executor, &jobs, &mut proxy.get_next());
            assert!(end.expect("fidl end").expect("end").is_empty());
            assert_eq!(jobs_run, 0);
        }
        assert!(executor.run_until_stalled(&mut task1).is_ready());
        assert!(executor.run_until_stalled(&mut task2).is_ready());
    }

    #[fuchsia::test]
    fn archive_accessor_server_offloads_inspect_and_not_logs() {
        let mut executor = fasync::TestExecutor::new();
        let scope = fasync::Scope::new();
        let (accessor, stream) =
            fidl::endpoints::create_proxy_and_stream::<ArchiveAccessorMarker>();
        let pipeline = Arc::new(Pipeline::for_test(None));
        let stats_inspector = Inspector::default();
        let log_repo = LogsRepository::new(
            create_ring_buffer(65536),
            std::iter::empty(),
            stats_inspector.root(),
            scope.new_child(),
        );
        let log_identity = Arc::new(ComponentIdentity::new(
            ExtendedMoniker::parse_str("./logging").unwrap(),
            "fuchsia-pkg://test",
        ));
        log_repo.get_log_container(log_identity).ingest_message(make_message(
            "msg",
            None,
            zx::BootInstant::from_nanos(1),
        ));
        let inspect_repo =
            Arc::new(InspectRepository::new(vec![Arc::downgrade(&pipeline)], scope.new_child()));
        let component_inspector = Inspector::default();
        component_inspector.root().record_int("k", 7);
        let tree_proxy = service::spawn_tree_server(
            component_inspector,
            TreeServerSendPreference::default(),
            &scope,
        )
        .into_proxy();
        let identity = Arc::new(ComponentIdentity::new(
            ExtendedMoniker::parse_str("./offloaded").unwrap(),
            "fuchsia-pkg://test",
        ));
        inspect_repo.add_inspect_handle(identity, InspectHandle::tree(tree_proxy, None::<&str>));

        let mut server = ArchiveAccessorServer::new(
            inspect_repo,
            log_repo,
            4,
            BatchRetrievalTimeout::max(),
            scope.new_child(),
        );
        let (worker, jobs) = InspectOffloadWorker::manual();
        server.inspect_offload_worker = worker;
        server.spawn_server(pipeline, stream);

        let snapshot_params = |data_type| StreamParameters {
            data_type: Some(data_type),
            stream_mode: Some(StreamMode::Snapshot),
            format: Some(Format::Json),
            client_selector_configuration: Some(ClientSelectorConfiguration::SelectAll(true)),
            ..Default::default()
        };

        // Filtering the component's Inspect is queued on the worker and has not run.
        let (inspect_iter, inspect_server) = fidl::endpoints::create_proxy::<BatchIteratorMarker>();
        accessor
            .stream_diagnostics(&snapshot_params(DataType::Inspect), inspect_server)
            .expect("stream inspect");
        let mut inspect_next = inspect_iter.get_next();
        assert!(executor.run_until_stalled(&mut inspect_next).is_pending());

        // The log is served while that job waits, so logs do not go through the worker.
        let (logs_iter, logs_server) = fidl::endpoints::create_proxy::<BatchIteratorMarker>();
        accessor
            .stream_diagnostics(&snapshot_params(DataType::Logs), logs_server)
            .expect("stream logs");
        assert_matches!(
            executor.run_until_stalled(&mut logs_iter.get_next()),
            Poll::Ready(Ok(Ok(batch))) if batch.len() == 1
        );

        // Filtering and serialization each run as one job.
        let (batch, jobs_run) = run_with_jobs(&mut executor, &jobs, &mut inspect_next);
        assert_eq!(batch.expect("inspect fidl").expect("inspect ok").len(), 1);
        assert_eq!(jobs_run, 2);
        let (end, jobs_run) = run_with_jobs(&mut executor, &jobs, &mut inspect_iter.get_next());
        assert!(end.expect("inspect fidl end").expect("end").is_empty());
        assert_eq!(jobs_run, 0);
    }

    #[fuchsia::test]
    fn dropped_batch_iterator_destroys_reader_stats_while_serialize_job_is_queued() {
        let mut executor = fasync::TestExecutor::new();
        let (worker, jobs) = InspectOffloadWorker::manual();
        let inspector = Inspector::default();
        let stats = AccessorStats::new(inspector.root().create_child("accessor"));
        let data = InspectDataBuilder::new(
            ExtendedMoniker::parse_str("./canceled").unwrap(),
            "fuchsia-pkg://test",
            Timestamp::from_nanos(1),
        )
        .with_hierarchy(hierarchy! { root: { key: "value" } })
        .build();
        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<BatchIteratorMarker>();
        let iterator = BatchIterator::new(
            futures::stream::iter([data]),
            stream.peekable(),
            StreamMode::Snapshot,
            Arc::new(stats.new_inspect_batch_iterator()),
            ftrace::Id::new(),
            BatchIteratorConfig {
                format: Format::Json,
                per_component_byte_limit: None,
                offload_worker: Some(worker),
                max_concurrent_serializations: NonZero::new(4).unwrap(),
            },
        )
        .expect("create batch iterator");
        let mut server_fut = iterator.run().boxed();

        // The request makes the server queue a job that serializes the item. The worker is a
        // manual one and this test never runs the job.
        let mut next_fut = proxy.get_next();
        assert!(executor.run_until_stalled(&mut next_fut).is_pending());
        assert!(executor.run_until_stalled(&mut server_fut).is_pending());

        // The client goes away, and the server ends while the job is queued.
        drop(next_fut);
        drop(proxy);
        assert_matches!(executor.run_until_stalled(&mut server_fut), Poll::Ready(Ok(())));
        drop(server_fut);

        // The queued job does not hold the stats of the connection, so they are gone already.
        assert_data_tree!(@executor executor, inspector, root: contains {
            accessor: contains {
                inspect: contains {
                    batch_iterator_connections: {},
                    reader_servers_destroyed: 1u64,
                }
            }
        });
        assert!(jobs.try_recv().is_ok(), "the job was queued and has not run");
    }

    fn make_inspect_data(moniker: &str, value: &str) -> Data<diagnostics_data::Inspect> {
        InspectDataBuilder::new(
            ExtendedMoniker::parse_str(moniker).unwrap(),
            "fuchsia-pkg://test",
            Timestamp::from_nanos(1),
        )
        .with_hierarchy(hierarchy! { root: { key: value } })
        .build()
    }

    #[fuchsia::test]
    fn batch_iterator_with_offload_polls_items_while_serialize_jobs_wait() {
        let mut executor = fasync::TestExecutor::new();
        let (worker, jobs) = InspectOffloadWorker::manual();
        let (items_sender, items) = mpsc::unbounded();
        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<BatchIteratorMarker>();
        let iterator = BatchIterator::new(
            items,
            stream.peekable(),
            StreamMode::Snapshot,
            Arc::new(AccessorStats::new(Node::default()).new_inspect_batch_iterator()),
            ftrace::Id::new(),
            BatchIteratorConfig {
                format: Format::Json,
                per_component_byte_limit: None,
                offload_worker: Some(worker),
                max_concurrent_serializations: NonZero::new(2).unwrap(),
            },
        )
        .expect("create batch iterator");
        let _server = fasync::Task::spawn(async move { iterator.run().await.unwrap() });
        let mut next_fut = proxy.get_next();

        items_sender.unbounded_send(make_inspect_data("./one", "a")).unwrap();
        assert!(executor.run_until_stalled(&mut next_fut).is_pending());
        let job1 = jobs.try_recv().expect("first job queued");

        // The next item is taken from the stream although the first job has not run.
        items_sender.unbounded_send(make_inspect_data("./two", "b")).unwrap();
        assert!(executor.run_until_stalled(&mut next_fut).is_pending());
        let job2 = jobs.try_recv().expect("second job queued while the first one waits");

        // Two jobs wait, which is the limit, so the third item has to wait for the first job.
        items_sender.unbounded_send(make_inspect_data("./three", "c")).unwrap();
        drop(items_sender);
        assert!(executor.run_until_stalled(&mut next_fut).is_pending());
        assert!(jobs.try_recv().is_err());
        job1();
        assert!(executor.run_until_stalled(&mut next_fut).is_pending());
        let job3 = jobs.try_recv().expect("third job queued after the first one ran");

        // The items keep their order even if their jobs finish in another one.
        job3();
        job2();
        let batch = assert_matches!(
            executor.run_until_stalled(&mut next_fut),
            Poll::Ready(Ok(Ok(batch))) => batch
        );
        let monikers: Vec<_> = batch
            .into_iter()
            .map(|content| deserialize_inspect(content, Format::Json).moniker)
            .collect();
        let expected =
            ["./one", "./two", "./three"].map(|m| ExtendedMoniker::parse_str(m).unwrap());
        assert_eq!(monikers, expected);
    }

    #[fuchsia::test]
    fn batch_iterator_with_offload_takes_budget_in_stream_order() {
        let mut executor = fasync::TestExecutor::new();
        let (worker, jobs) = InspectOffloadWorker::manual();
        let first = make_inspect_data("./component", "first");
        let second = make_inspect_data("./component", "second");
        let size_of = |data: &Data<diagnostics_data::Inspect>| {
            SerializedVmo::serialize(data, DataType::Inspect, Format::Json).unwrap().size as usize
        };
        // Either item fits alone, but not both, so the one that is counted second is truncated.
        let budget = size_of(&first).max(size_of(&second));

        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<BatchIteratorMarker>();
        let iterator = BatchIterator::new(
            futures::stream::iter([first, second]),
            stream.peekable(),
            StreamMode::Snapshot,
            Arc::new(AccessorStats::new(Node::default()).new_inspect_batch_iterator()),
            ftrace::Id::new(),
            BatchIteratorConfig {
                format: Format::Json,
                per_component_byte_limit: Some(budget),
                offload_worker: Some(worker),
                max_concurrent_serializations: NonZero::new(2).unwrap(),
            },
        )
        .expect("create batch iterator");
        let _server = fasync::Task::spawn(async move { iterator.run().await.unwrap() });
        let mut next_fut = proxy.get_next();
        assert!(executor.run_until_stalled(&mut next_fut).is_pending());

        let queued_jobs: Vec<_> = jobs.try_iter().collect();
        assert_eq!(queued_jobs.len(), 2);
        for job in queued_jobs.into_iter().rev() {
            job();
        }
        let batch = assert_matches!(
            executor.run_until_stalled(&mut next_fut),
            Poll::Ready(Ok(Ok(batch))) => batch
        );
        let [first, second] = <[_; 2]>::try_from(batch)
            .expect("two items")
            .map(|content| deserialize_inspect(content, Format::Json));
        assert_eq!(first.payload, Some(hierarchy! { root: { key: "first" } }));
        assert_eq!(second.payload, None);
        assert!(second.metadata.errors.is_some());
    }
}
