// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Error;
use fidl_fuchsia_feedback::{
    Annotation, Attachment, CrashReport, CrashReporterMarker, CrashReporterProxy,
};
use fidl_fuchsia_mem::Buffer as MemBuffer;
use fuchsia_async::{self as fasync, TimeoutExt as _};
use fuchsia_component_client::connect_to_protocol;
use fuchsia_sync::Mutex;
use fxfs::errors::FxfsError;
use fxfs::fsck::errors::FsckIssue;
use fxfs::log::*;
use std::fmt::Write as _;
use std::sync::Arc;

const FSCK_WARNING_CRASH_SIGNATURE: &str = "fuchsia-fxfs-fsck-warning";
const FSCK_WARNINGS_ATTACHMENT_KEY: &str = "fxfs_fsck_warnings.txt";
const FSCK_ERROR_CRASH_SIGNATURE: &str = "fuchsia-fxfs-fsck-error";
const FSCK_ERRORS_ATTACHMENT_KEY: &str = "fxfs_fsck_errors.txt";
const MAX_RECORDED_ISSUES: usize = 1000;
const MAX_ATTACHMENT_BYTES: usize = 64 * 1024;
const CRASH_REPORT_SHUTDOWN_DRAIN_TIMEOUT: zx::MonotonicDuration =
    zx::MonotonicDuration::from_seconds(5);

#[derive(Clone, Copy, Debug)]
pub(crate) enum FsckScope<'a> {
    Filesystem,
    Volume { store_id: u64, name: &'a str },
}

impl FsckScope<'_> {
    fn annotation_value(&self) -> String {
        match self {
            Self::Filesystem => "filesystem".to_string(),
            Self::Volume { name, .. } if matches!(*name, "blob" | "data" | "unencrypted") => {
                format!("volume:{name}")
            }
            Self::Volume { store_id, .. } => format!("volume:{store_id}"),
        }
    }
}

#[derive(Default)]
struct IssueLog {
    details: String,
    total_count: usize,
    displayed_count: usize,
    capped: bool,
}

impl IssueLog {
    fn record(&mut self, issue: &FsckIssue) {
        self.total_count += 1;
        if self.capped || self.displayed_count >= MAX_RECORDED_ISSUES {
            self.capped = true;
            return;
        }
        let prev_len = self.details.len();
        if !self.details.is_empty() {
            self.details.push('\n');
        }
        self.details.push_str(&issue.to_string());
        if self.details.len() > MAX_ATTACHMENT_BYTES {
            if prev_len == 0 {
                let end = (0..=MAX_ATTACHMENT_BYTES)
                    .rfind(|&i| self.details.is_char_boundary(i))
                    .unwrap_or(0);
                self.details.truncate(end);
                self.displayed_count = 1;
            } else {
                self.details.truncate(prev_len);
            }
            self.capped = true;
            return;
        }
        self.displayed_count += 1;
    }

    fn into_attachment_text(mut self, noun_plural: &str) -> String {
        if self.total_count > self.displayed_count {
            if !self.details.is_empty() {
                self.details.push('\n');
            }
            let _ = write!(
                self.details,
                "... ({} more {noun_plural} omitted)",
                self.total_count - self.displayed_count
            );
        }
        self.details
    }
}

#[derive(Default)]
struct CollectorState {
    warnings: IssueLog,
    errors: IssueLog,
}

#[derive(Clone, Default)]
pub(crate) struct FsckIssueCollector(Arc<Mutex<CollectorState>>);

impl FsckIssueCollector {
    pub(crate) fn on_error(&self) -> Box<dyn Fn(&FsckIssue) + Send + Sync> {
        let state = self.0.clone();
        Box::new(move |issue| {
            issue.log();
            let mut state = state.lock();
            if issue.is_error() {
                state.errors.record(issue);
            } else {
                state.warnings.record(issue);
            }
        })
    }
}

fn build_attachment(key: &str, details: String) -> Option<Attachment> {
    let bytes = details.as_bytes();
    let vmo = zx::Vmo::create(bytes.len() as u64).ok()?;
    vmo.write(bytes, 0).ok()?;
    Some(Attachment { key: key.to_string(), value: MemBuffer { vmo, size: bytes.len() as u64 } })
}

fn format_fallback_error(err: &Error) -> String {
    let root = err.root_cause();
    if let Some(fxfs_err) = root.downcast_ref::<FxfsError>() {
        return format!("Fsck failed: {fxfs_err:?} ({fxfs_err})");
    }
    if let Some(status) = root.downcast_ref::<zx::Status>() {
        return format!("Fsck failed with status {status}");
    }
    "Fsck failed with an internal error".to_string()
}

pub(crate) fn build_report_for_result<T>(
    scope: FsckScope<'_>,
    collector: &FsckIssueCollector,
    res: &Result<T, Error>,
) -> Option<(CrashReport, &'static str, usize)> {
    let state = std::mem::take(&mut *collector.0.lock());
    let error_info = res.as_ref().err().map(|err| {
        if state.errors.total_count > 0 {
            (state.errors.total_count, state.errors.into_attachment_text("errors"))
        } else {
            (1, format_fallback_error(err))
        }
    });
    if error_info.is_none() && state.warnings.total_count == 0 {
        return None;
    }

    let mut annotations =
        vec![Annotation { key: "fxfs.fsck.scope".to_string(), value: scope.annotation_value() }];
    let mut attachments = Vec::new();

    let (signature, kind, count) = if let Some((error_count, error_details)) = error_info {
        annotations.push(Annotation {
            key: "fxfs.fsck.error_count".to_string(),
            value: error_count.to_string(),
        });
        if let Some(attachment) = build_attachment(FSCK_ERRORS_ATTACHMENT_KEY, error_details) {
            attachments.push(attachment);
        }
        (FSCK_ERROR_CRASH_SIGNATURE, "errors", error_count)
    } else {
        (FSCK_WARNING_CRASH_SIGNATURE, "warnings", state.warnings.total_count)
    };

    if state.warnings.total_count > 0 {
        annotations.push(Annotation {
            key: "fxfs.fsck.warning_count".to_string(),
            value: state.warnings.total_count.to_string(),
        });
        let warning_details = state.warnings.into_attachment_text("warnings");
        if let Some(attachment) = build_attachment(FSCK_WARNINGS_ATTACHMENT_KEY, warning_details) {
            attachments.push(attachment);
        }
    }

    let report = CrashReport {
        program_name: Some("fxfs".to_string()),
        crash_signature: Some(signature.to_string()),
        is_fatal: Some(false),
        annotations: Some(annotations),
        attachments: (!attachments.is_empty()).then_some(attachments),
        ..Default::default()
    };
    Some((report, kind, count))
}

type CrashReporterConnector = Arc<dyn Fn() -> Result<CrashReporterProxy, Error> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct FsckCrashReporter {
    scope: Arc<Mutex<Option<fasync::Scope>>>,
    connect: CrashReporterConnector,
}

impl FsckCrashReporter {
    pub(crate) fn new() -> Self {
        Self::new_inner(Arc::new(|| connect_to_protocol::<CrashReporterMarker>()))
    }

    #[cfg(test)]
    pub(crate) fn with_connector(
        connect: impl Fn() -> Result<CrashReporterProxy, Error> + Send + Sync + 'static,
    ) -> Self {
        Self::new_inner(Arc::new(connect))
    }

    fn new_inner(connect: CrashReporterConnector) -> Self {
        Self { scope: Arc::new(Mutex::new(None)), connect }
    }

    pub(crate) fn report_result<T>(
        &self,
        scope: FsckScope<'_>,
        collector: &FsckIssueCollector,
        res: &Result<T, Error>,
    ) {
        if let Some((report, kind, count)) = build_report_for_result(scope, collector, res) {
            self.spawn_report(scope.annotation_value(), kind, report, count);
        }
    }

    fn spawn_report(
        &self,
        scope_label: String,
        kind: &'static str,
        report: CrashReport,
        count: usize,
    ) {
        let scope = self
            .scope
            .lock()
            .get_or_insert_with(|| fasync::Scope::new_with_name("fxfs-crash-reports"))
            .to_handle();
        let connect = self.connect.clone();
        scope.spawn(async move {
            let proxy = match connect() {
                Ok(proxy) => proxy,
                Err(error) => {
                    warn!(error:?, kind; "Failed to connect to CrashReporter for fsck issues");
                    return;
                }
            };
            match proxy.file_report(report).await {
                Ok(Ok(_)) => {
                    warn!(
                        scope = scope_label.as_str(),
                        kind,
                        count;
                        "Filed non-fatal crash report for fsck issues"
                    );
                }
                Ok(Err(error)) => {
                    warn!(error:?, kind; "CrashReporter returned error for fsck issues");
                }
                Err(error) => {
                    warn!(error:?, kind; "Failed to send fsck crash report");
                }
            }
        });
    }

    pub(crate) async fn shutdown(&self) {
        let scope = self.scope.lock().take();
        if let Some(scope) = scope {
            scope
                .on_no_tasks()
                .on_timeout(CRASH_REPORT_SHUTDOWN_DRAIN_TIMEOUT, || {
                    warn!(
                        "Timed out draining fsck crash reports on shutdown; cancelling remaining \
                         tasks"
                    );
                })
                .await;
            scope.cancel().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FsckCrashReporter, FsckIssueCollector, FsckScope, MAX_ATTACHMENT_BYTES,
        MAX_RECORDED_ISSUES, build_report_for_result,
    };
    use crate::fuchsia::component::{Component, new_block_client};
    use anyhow::Error;
    use fidl_fuchsia_feedback::{
        CrashReport, CrashReporterMarker, CrashReporterRequest, FileReportResults, FilingError,
    };
    use fidl_fuchsia_fs::AdminMarker;
    use fidl_fuchsia_fs_startup::{CheckOptions, StartOptions, StartupMarker, VolumeMarker};
    use fidl_fuchsia_io as fio;
    use fidl_fuchsia_process_lifecycle::LifecycleMarker;
    use fuchsia_async as fasync;
    use fuchsia_component_client::{
        connect_to_named_protocol_at_dir_root, connect_to_protocol_at_dir_svc,
    };
    use futures::channel::mpsc;
    use futures::future::FutureExt;
    use futures::{StreamExt, TryStreamExt, pin_mut, select};
    use fxfs::errors::FxfsError;
    use fxfs::filesystem::FxFilesystem;
    use fxfs::fsck::errors::{Allocation, FsckError, FsckFatal, FsckIssue, FsckWarning};
    use fxfs::lsm_tree::types::Item;
    use fxfs::object_store::allocator::{AllocatorKey, AllocatorValue};
    use fxfs::object_store::transaction::{Options, lock_keys};
    use fxfs::object_store::volume::root_volume;
    use fxfs::object_store::{HandleOptions, NewChildStoreOptions, ObjectStore};
    use std::sync::Arc;
    use storage_device::DeviceHolder;
    use storage_device::block_device::BlockDevice;
    use test_vmo_backed_block_server::VmoBackedServer;

    const BLOCK_SIZE: u32 = 512;
    const BLOCK_COUNT: u64 = 16384;

    fn mock_crash_reporter(
        scope: &fasync::Scope,
    ) -> (FsckCrashReporter, mpsc::UnboundedReceiver<CrashReport>) {
        let (tx, rx) = mpsc::unbounded();
        let scope_handle = scope.to_handle();
        let reporter = FsckCrashReporter::with_connector(move || {
            let (proxy, mut stream) =
                fidl::endpoints::create_proxy_and_stream::<CrashReporterMarker>();
            let tx = tx.clone();
            scope_handle.spawn(async move {
                while let Ok(Some(CrashReporterRequest::FileReport { report, responder })) =
                    stream.try_next().await
                {
                    let _ = tx.unbounded_send(report);
                    let _ = responder.send(Ok(&FileReportResults::default()));
                }
            });
            Ok(proxy)
        });
        (reporter, rx)
    }

    fn annotation_value<'a>(report: &'a CrashReport, key: &str) -> &'a str {
        report
            .annotations
            .as_deref()
            .expect("missing annotations")
            .iter()
            .find(|a| a.key == key)
            .map(|a| a.value.as_str())
            .unwrap_or_else(|| panic!("missing annotation {key}"))
    }

    fn read_attachment_text(report: &CrashReport, key: &str) -> String {
        let attachment = report
            .attachments
            .as_deref()
            .expect("missing attachments")
            .iter()
            .find(|a| a.key == key)
            .unwrap_or_else(|| panic!("missing attachment {key}"));
        let mut buf = vec![0u8; attachment.value.size as usize];
        attachment.value.vmo.read(&mut buf, 0).expect("vmo read failed");
        String::from_utf8(buf).expect("invalid utf8")
    }

    async fn create_orphan(store: &Arc<ObjectStore>) {
        let mut txn =
            store.new_transaction(lock_keys![], Options::default()).await.expect("new_transaction");
        ObjectStore::create_object(store, &mut txn, HandleOptions::default(), None)
            .await
            .expect("create_object failed");
        txn.commit().await.expect("commit failed");
    }

    async fn run_component_test<F, Fut>(f: F) -> Vec<CrashReport>
    where
        F: FnOnce(fio::DirectoryProxy, mpsc::UnboundedReceiver<CrashReport>) -> Fut,
        Fut: std::future::Future<Output = mpsc::UnboundedReceiver<CrashReport>>,
    {
        let (client_end, server_end) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        let (lifecycle_client, lifecycle_server) =
            fidl::endpoints::create_proxy::<LifecycleMarker>();
        let test_scope = fasync::Scope::new();
        let (crash_reporter, crash_reports) = mock_crash_reporter(&test_scope);
        let mut component_task = Box::pin(
            async {
                Component::with_crash_reporter(crash_reporter)
                    .run(server_end.into_channel(), Some(lifecycle_server.into_channel()))
                    .await
                    .expect("Failed to run component");
            }
            .fuse(),
        );
        let task = async {
            let rx = f(client_end, crash_reports).await;
            drop(lifecycle_client);
            rx
        }
        .fuse();
        pin_mut!(task);
        let crash_reports = loop {
            select! {
                () = component_task => {},
                rx = task => break rx,
            }
        };
        component_task.await;
        test_scope.cancel().await;
        crash_reports.collect().await
    }

    #[fuchsia::test]
    fn test_issue_collector_and_report_building() {
        // Warning collection, known volume scope formatting, and PII redaction.
        let collector = FsckIssueCollector::default();
        let on_error = collector.on_error();
        on_error(&FsckIssue::Warning(FsckWarning::OrphanedObject(9, 42)));
        on_error(&FsckIssue::Warning(FsckWarning::InvalidObjectIdInStore(
            9,
            (&"secret_filename.pdf").into(),
            (&"secret_symlink_target").into(),
        )));
        let (report, kind, count) = build_report_for_result(
            FsckScope::Volume { store_id: 9, name: "data" },
            &collector,
            &Ok(()),
        )
        .expect("expected warning report");
        assert_eq!((kind, count), ("warnings", 2));
        assert_eq!(report.program_name.as_deref(), Some("fxfs"));
        assert_eq!(report.is_fatal, Some(false));
        assert_eq!(report.crash_signature.as_deref(), Some("fuchsia-fxfs-fsck-warning"));
        assert_eq!(annotation_value(&report, "fxfs.fsck.scope"), "volume:data");
        assert_eq!(annotation_value(&report, "fxfs.fsck.warning_count"), "2");
        assert_eq!(report.attachments.as_deref().unwrap().len(), 1);
        let text = read_attachment_text(&report, "fxfs_fsck_warnings.txt");
        assert!(text.contains("Orphaned object 42 was found in store 9"), "{text}");
        assert!(text.contains("Store 9 has an invalid object ID"), "{text}");
        assert!(!text.contains("secret_filename.pdf"));
        assert!(!text.contains("secret_symlink_target"));

        // Non-standard volume names are redacted to store IDs, and errors also include warnings.
        let collector = FsckIssueCollector::default();
        let on_error = collector.on_error();
        on_error(&FsckIssue::Warning(FsckWarning::OrphanedObject(9, 1)));
        on_error(&FsckIssue::Error(FsckError::MalformedObjectRecord(
            9,
            (&"secret_filename.pdf").into(),
            (&"secret_symlink_target").into(),
        )));
        on_error(&FsckIssue::Fatal(FsckFatal::MalformedLayerFile(9, 42)));
        let (report, kind, count) = build_report_for_result(
            FsckScope::Volume { store_id: 9, name: "custom" },
            &collector,
            &Err::<(), _>(Error::new(FxfsError::Inconsistent)),
        )
        .expect("expected error report");
        assert_eq!((kind, count), ("errors", 2));
        assert_eq!(report.crash_signature.as_deref(), Some("fuchsia-fxfs-fsck-error"));
        assert_eq!(annotation_value(&report, "fxfs.fsck.scope"), "volume:9");
        assert_eq!(annotation_value(&report, "fxfs.fsck.error_count"), "2");
        assert_eq!(annotation_value(&report, "fxfs.fsck.warning_count"), "1");
        let text = read_attachment_text(&report, "fxfs_fsck_errors.txt");
        assert!(text.contains("Object record in store 9 has mismatched key and value"), "{text}");
        assert!(text.contains("Layer file 42 in object store 9 is malformed"), "{text}");
        assert!(!text.contains("secret_filename.pdf"));
        assert!(!text.contains("secret_symlink_target"));
        let warning_text = read_attachment_text(&report, "fxfs_fsck_warnings.txt");
        assert!(warning_text.contains("Orphaned object 1 was found in store 9"), "{warning_text}");

        // Fallback error report redacts anyhow context when no structured errors were recorded.
        let (fallback, _, fallback_count) = build_report_for_result(
            FsckScope::Filesystem,
            &FsckIssueCollector::default(),
            &Err::<(), _>(Error::new(FxfsError::Inconsistent).context("secret_path")),
        )
        .expect("expected fallback report");
        assert_eq!(fallback_count, 1);
        assert_eq!(annotation_value(&fallback, "fxfs.fsck.error_count"), "1");
        assert_eq!(fallback.attachments.as_deref().unwrap().len(), 1);
        let fallback_text = read_attachment_text(&fallback, "fxfs_fsck_errors.txt");
        assert!(fallback_text.contains("Inconsistent"), "{fallback_text}");
        assert!(!fallback_text.contains("secret_path"));

        // Warning cap truncates at MAX_RECORDED_ISSUES without crowding out errors.
        let collector = FsckIssueCollector::default();
        let on_error = collector.on_error();
        let extra_warnings = 5;
        for i in 0..(MAX_RECORDED_ISSUES + extra_warnings) {
            on_error(&FsckIssue::Warning(FsckWarning::OrphanedObject(9, i as u64)));
        }
        on_error(&FsckIssue::Error(FsckError::UnexpectedObjectInGraveyard(77)));
        let (report, _, _) = build_report_for_result(
            FsckScope::Filesystem,
            &collector,
            &Err::<(), _>(Error::new(FxfsError::Inconsistent)),
        )
        .unwrap();
        assert_eq!(annotation_value(&report, "fxfs.fsck.error_count"), "1");
        assert_eq!(
            annotation_value(&report, "fxfs.fsck.warning_count"),
            (MAX_RECORDED_ISSUES + extra_warnings).to_string()
        );
        let error_text = read_attachment_text(&report, "fxfs_fsck_errors.txt");
        assert!(error_text.contains("non-file object 77"), "{error_text}");
        let warning_text = read_attachment_text(&report, "fxfs_fsck_warnings.txt");
        assert!(warning_text.ends_with("\n... (5 more warnings omitted)"), "{warning_text}");

        // Byte-size cap prevents large multi-item issues from producing unbounded VMOs.
        let alloc_item = Item::new(
            AllocatorKey { device_range: (0..4096).into() },
            AllocatorValue::Abs { count: 1, owner_object_id: 2 },
        );
        let large_issue = FsckIssue::Error(FsckError::ExtraAllocations(vec![
            Allocation::from(
                alloc_item.as_item_ref(),
            );
            16
        ]));
        let collector = FsckIssueCollector::default();
        let on_error = collector.on_error();
        for _ in 0..200 {
            on_error(&large_issue);
        }
        let (report, _, _) = build_report_for_result(
            FsckScope::Filesystem,
            &collector,
            &Err::<(), _>(Error::new(FxfsError::Inconsistent)),
        )
        .unwrap();
        let text = read_attachment_text(&report, "fxfs_fsck_errors.txt");
        assert!(text.contains("more errors omitted)"), "{text}");
        assert!(text.len() <= MAX_ATTACHMENT_BYTES + 64, "attachment too large: {}", text.len());
    }

    #[fuchsia::test]
    async fn test_fsck_crash_reporter_handles_errors() {
        let collector = FsckIssueCollector::default();
        collector.on_error()(&FsckIssue::Warning(FsckWarning::OrphanedObject(9, 42)));

        let (proxy, mut stream) = fidl::endpoints::create_proxy_and_stream::<CrashReporterMarker>();
        let proxy_slot = std::sync::Mutex::new(Some(proxy));
        let reporter = FsckCrashReporter::with_connector(move || {
            Ok(proxy_slot.lock().unwrap().take().unwrap())
        });
        let server_fut = async move {
            let Some(CrashReporterRequest::FileReport { responder, .. }) =
                stream.try_next().await.expect("stream failed")
            else {
                panic!("Expected FileReport request");
            };
            responder.send(Err(FilingError::InvalidArgsError)).expect("responder send failed");
        };
        reporter.report_result(FsckScope::Filesystem, &collector, &Ok(()));
        futures::join!(server_fut, reporter.shutdown());

        // FIDL peer closed before responding.
        let collector = FsckIssueCollector::default();
        collector.on_error()(&FsckIssue::Warning(FsckWarning::OrphanedObject(9, 42)));
        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<CrashReporterMarker>();
        drop(stream);
        let proxy_slot = std::sync::Mutex::new(Some(proxy));
        let reporter = FsckCrashReporter::with_connector(move || {
            Ok(proxy_slot.lock().unwrap().take().unwrap())
        });
        reporter.report_result(FsckScope::Filesystem, &collector, &Ok(()));
        reporter.shutdown().await;
    }

    #[fuchsia::test(threads = 2)]
    async fn test_fsck_error_crash_reports_on_start_and_check() {
        let block_server = Arc::new(
            VmoBackedServer::new(BLOCK_COUNT, BLOCK_SIZE, &[])
                .expect("Failed to create VmoBackedServer"),
        );
        let unformatted_server = Arc::new(
            VmoBackedServer::new(BLOCK_COUNT, BLOCK_SIZE, &[])
                .expect("Failed to create unformatted VmoBackedServer"),
        );
        {
            let fs = FxFilesystem::new_empty(DeviceHolder::new(
                BlockDevice::new(
                    new_block_client(block_server.connect()).await.expect("block client"),
                    false,
                )
                .await
                .unwrap(),
            ))
            .await
            .expect("FxFilesystem::new_empty failed");
            fs.close().await.expect("close failed");
        }

        let extra_reports = run_component_test(|client_end, mut crash_reports| async move {
            let startup_proxy =
                connect_to_protocol_at_dir_svc::<StartupMarker>(&client_end).expect("Startup");
            let admin_proxy =
                connect_to_protocol_at_dir_svc::<AdminMarker>(&client_end).expect("Admin");

            // Healthy filesystem succeeds with fsck_before_start and files no crash reports.
            startup_proxy
                .start(
                    block_server.connect(),
                    &StartOptions { fsck_before_start: Some(true), ..Default::default() },
                )
                .await
                .expect("Start failed (FIDL)")
                .expect("Start with fsck_before_start failed on healthy fs");
            admin_proxy.shutdown().await.expect("shutdown failed");
            assert!(crash_reports.try_recv().is_err());

            // Inject an extra allocation so fsck fails.
            {
                let fs = FxFilesystem::open(DeviceHolder::new(
                    BlockDevice::new(
                        new_block_client(block_server.connect()).await.expect("block client"),
                        false,
                    )
                    .await
                    .unwrap(),
                ))
                .await
                .expect("FxFilesystem::open failed");
                let mut txn = fs
                    .root_store()
                    .new_transaction(lock_keys![], Options::default())
                    .await
                    .expect("new_transaction failed");
                let end = fs.block_size().align_down(BLOCK_COUNT * BLOCK_SIZE as u64);
                fs.allocator()
                    .mark_allocated(&mut txn, 4, end - fs.block_size()..end)
                    .expect("mark_allocated failed");
                txn.commit().await.expect("commit failed");
                fs.close().await.expect("close failed");
            }

            // Start with fsck_before_start fails, stays stopped, and files an error crash report.
            let status = startup_proxy
                .start(
                    block_server.connect(),
                    &StartOptions { fsck_before_start: Some(true), ..Default::default() },
                )
                .await
                .expect("Start failed (FIDL)")
                .expect_err("Start with fsck_before_start succeeded on corrupt fs");
            assert_eq!(zx::Status::err_from_raw(status), zx::Status::INTERNAL);
            let report = crash_reports.next().await.expect("missing Start fsck error report");
            assert_eq!(report.crash_signature.as_deref(), Some("fuchsia-fxfs-fsck-error"));
            assert_eq!(annotation_value(&report, "fxfs.fsck.scope"), "filesystem");
            let text = read_attachment_text(&report, "fxfs_fsck_errors.txt");
            assert!(text.contains("Unexpected allocations"), "unexpected attachment: {text}");

            // Startup::Check must also fail and file an error crash report.
            let status = startup_proxy
                .check(block_server.connect(), CheckOptions::default())
                .await
                .expect("Check failed (FIDL)")
                .expect_err("Check succeeded on corrupt fs");
            assert_eq!(zx::Status::err_from_raw(status), zx::Status::INTERNAL);
            let report = crash_reports.next().await.expect("missing Check fsck error report");
            assert_eq!(report.crash_signature.as_deref(), Some("fuchsia-fxfs-fsck-error"));
            assert_eq!(annotation_value(&report, "fxfs.fsck.scope"), "filesystem");

            // Missing superblocks fail before fsck runs: Start without fsck_before_start files
            // nothing; Start with fsck_before_start and Check both file a fallback error report.
            let _ = startup_proxy
                .start(unformatted_server.connect(), &StartOptions::default())
                .await
                .expect("Start failed (FIDL)")
                .expect_err("Start succeeded on unformatted image");
            let _ = startup_proxy
                .start(
                    unformatted_server.connect(),
                    &StartOptions { fsck_before_start: Some(true), ..Default::default() },
                )
                .await
                .expect("Start failed (FIDL)")
                .expect_err("Start with fsck_before_start succeeded on unformatted image");
            let report = crash_reports.next().await.expect("missing fallback Start error");
            assert_eq!(report.crash_signature.as_deref(), Some("fuchsia-fxfs-fsck-error"));
            assert_eq!(annotation_value(&report, "fxfs.fsck.error_count"), "1");
            assert!(!read_attachment_text(&report, "fxfs_fsck_errors.txt").is_empty());

            let _ = startup_proxy
                .check(unformatted_server.connect(), CheckOptions::default())
                .await
                .expect("Check failed (FIDL)")
                .expect_err("Check succeeded on unformatted image");
            let report = crash_reports.next().await.expect("missing fallback Check error");
            assert_eq!(report.crash_signature.as_deref(), Some("fuchsia-fxfs-fsck-error"));
            assert_eq!(annotation_value(&report, "fxfs.fsck.error_count"), "1");

            // Subsequent Start without fsck_before_start still works after failed starts.
            startup_proxy
                .start(block_server.connect(), &StartOptions::default())
                .await
                .expect("Start failed (FIDL)")
                .expect("Subsequent Start failed");
            connect_to_protocol_at_dir_svc::<AdminMarker>(&client_end)
                .expect("Admin")
                .shutdown()
                .await
                .expect("shutdown failed");
            crash_reports
        })
        .await;
        assert!(extra_reports.is_empty(), "unexpected extra crash reports: {extra_reports:?}");
    }

    #[fuchsia::test(threads = 2)]
    async fn test_start_with_fsck_before_start_and_check_warnings_do_not_block_shutdown() {
        let block_server = Arc::new(
            VmoBackedServer::new(BLOCK_COUNT, BLOCK_SIZE, &[])
                .expect("Failed to create VmoBackedServer"),
        );

        let custom_store_id = {
            let fs = FxFilesystem::new_empty(DeviceHolder::new(
                BlockDevice::new(
                    new_block_client(block_server.connect()).await.expect("block client"),
                    false,
                )
                .await
                .unwrap(),
            ))
            .await
            .expect("FxFilesystem::new_empty failed");
            create_orphan(&fs.root_store()).await;
            let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
            let blob_vol = root_vol
                .new_volume("blob", NewChildStoreOptions::default())
                .await
                .expect("new_volume blob failed");
            create_orphan(&blob_vol).await;
            let custom_vol = root_vol
                .new_volume("custom", NewChildStoreOptions::default())
                .await
                .expect("new_volume custom failed");
            create_orphan(&custom_vol).await;
            let custom_store_id = custom_vol.store_object_id();
            fs.close().await.expect("close failed");
            custom_store_id
        };

        let reports = run_component_test(|client_end, crash_reports| async move {
            let startup_proxy =
                connect_to_protocol_at_dir_svc::<StartupMarker>(&client_end).expect("Startup");
            startup_proxy
                .check(block_server.connect(), CheckOptions::default())
                .await
                .expect("Check failed (FIDL)")
                .expect("Check failed on fs with warnings");
            startup_proxy
                .start(
                    block_server.connect(),
                    &StartOptions { fsck_before_start: Some(true), ..Default::default() },
                )
                .await
                .expect("Start failed (FIDL)")
                .expect("Start with fsck_before_start failed on fs with warnings");

            for name in ["blob", "custom"] {
                let vol_proxy = connect_to_named_protocol_at_dir_root::<VolumeMarker>(
                    &client_end,
                    &format!("volumes/{name}"),
                )
                .expect("connect volume");
                vol_proxy
                    .check(CheckOptions::default())
                    .await
                    .expect("FIDL")
                    .expect("check failed");
            }
            connect_to_protocol_at_dir_svc::<AdminMarker>(&client_end)
                .expect("Admin")
                .shutdown()
                .await
                .expect("shutdown failed");
            crash_reports
        })
        .await;

        assert_eq!(reports.len(), 4, "expected 4 drained warning reports, got {reports:?}");
        for report in &reports {
            assert_eq!(report.crash_signature.as_deref(), Some("fuchsia-fxfs-fsck-warning"));
        }
        // Crash reports are filed concurrently in background tasks, so they may arrive in any
        // order.
        let mut actual_scopes: Vec<&str> =
            reports.iter().map(|report| annotation_value(report, "fxfs.fsck.scope")).collect();
        actual_scopes.sort_unstable();
        let custom_scope = format!("volume:{custom_store_id}");
        let mut expected_scopes =
            vec!["filesystem", "filesystem", "volume:blob", custom_scope.as_str()];
        expected_scopes.sort_unstable();
        assert_eq!(actual_scopes, expected_scopes);
    }
}
