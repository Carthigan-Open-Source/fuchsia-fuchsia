// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::resource_accessor::{
    RemoteIoctl, RemoteMemoryAccessor, RemoteResourceAccessor, ResourceAccessor,
};
use fidl::endpoints::{RequestStream, ServerEnd, create_endpoints};
use fidl_fuchsia_posix as fposix;
use fidl_fuchsia_starnix_binder as fbinder;
use fidl_fuchsia_starnix_binder::FileFlags;
use fuchsia_async as fasync;
use fuchsia_async::LocalExecutor;
use futures::TryStreamExt;
use starnix_core::device::mem::new_null_file;
use starnix_core::fs::fuchsia::sync_file::{SyncFence, SyncFile, SyncPoint, Timeline};
use starnix_core::mm::{MemoryAccessor, MemoryAccessorExt};
use starnix_core::testing::*;
use starnix_core::vfs::{FdFlags, FdNumber};
use starnix_logging::log_warn;
use starnix_types::convert::IntoFidl;
use starnix_uapi::auth::Credentials;
use starnix_uapi::errno;
use starnix_uapi::open_flags::OpenFlags;
use static_assertions::const_assert;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;

fn assert_flags_are_equivalent(f1: fbinder::FileFlags, f2: OpenFlags) {
    assert_eq!(f1, f2.into_fidl());
    assert_eq!(f2, f1.into_fidl());
}

#[::fuchsia::test]
fn test_flags_conversion() {
    assert_flags_are_equivalent(
        fbinder::FileFlags::RIGHT_READABLE | fbinder::FileFlags::RIGHT_WRITABLE,
        OpenFlags::RDWR,
    );
    assert_flags_are_equivalent(fbinder::FileFlags::RIGHT_READABLE, OpenFlags::RDONLY);
    assert_flags_are_equivalent(fbinder::FileFlags::RIGHT_WRITABLE, OpenFlags::WRONLY);
    assert_flags_are_equivalent(
        fbinder::FileFlags::RIGHT_READABLE | fbinder::FileFlags::DIRECTORY,
        OpenFlags::DIRECTORY,
    );
}

pub type TestFdTable = BTreeMap<i32, fbinder::FileHandle>;

/// Run a test implementation of the ProcessAccessor protocol.
/// The test implementation starts with an empty fd table, and updates it depending on the
/// client calls. The future will resolve when the client is disconnected and return the
/// current fd table at that point.
pub async fn run_process_accessor(
    server_end: ServerEnd<fbinder::ProcessAccessorMarker>,
) -> Result<TestFdTable, anyhow::Error> {
    let mut stream = fbinder::ProcessAccessorRequestStream::from_channel(
        fasync::Channel::from_channel(server_end.into_channel()),
    );
    // The fd table is per connection.
    let mut next_fd = 0;
    let mut fds: TestFdTable = Default::default();
    'event_loop: while let Some(event) = stream.try_next().await? {
        match event {
            fbinder::ProcessAccessorRequest::WriteMemory { address, content, responder } => {
                let size = content.get_content_size()?;
                // SAFETY: This is not safe and rely on the client being correct.
                let buffer =
                    unsafe { std::slice::from_raw_parts_mut(address as *mut u8, size as usize) };
                content.read(buffer, 0)?;
                responder.send(Ok(()))?;
            }
            fbinder::ProcessAccessorRequest::WriteBytes { address, bytes, responder } => {
                // SAFETY: This is not safe and rely on the client being correct.
                let buffer =
                    unsafe { std::slice::from_raw_parts_mut(address as *mut u8, bytes.len()) };
                buffer.copy_from_slice(bytes.as_slice());
                responder.send(Ok(()))?;
            }
            fbinder::ProcessAccessorRequest::FileRequest { payload, responder } => {
                let mut response = fbinder::FileResponse::default();
                for fd in payload.close_requests.unwrap_or(vec![]) {
                    if fds.remove(&fd).is_none() {
                        responder.send(Err(fposix::Errno::Ebadf))?;
                        continue 'event_loop;
                    }
                }
                for fd in payload.get_requests.unwrap_or(vec![]) {
                    if let Some(file) = fds.remove(&fd) {
                        response.get_responses.get_or_insert_with(Vec::new).push(file);
                    } else {
                        responder.send(Err(fposix::Errno::Ebadf))?;
                        continue 'event_loop;
                    }
                }
                for mut file in payload.add_requests.unwrap_or(vec![]) {
                    let fd = next_fd;
                    next_fd += 1;
                    // NOTE: For tests, we fake a flag. As we add, then get. In production, the
                    // flags for a get would come from the underlying handle.s
                    file.flags = Some(FileFlags::RIGHT_READABLE);
                    fds.insert(fd, file);
                    response.add_responses.get_or_insert_with(Vec::new).push(fd);
                }
                responder.send(Ok(response))?;
            }
            fbinder::ProcessAccessorRequest::_UnknownMethod { ordinal, .. } => {
                log_warn!("Unknown ProcessAccessor ordinal: {}", ordinal);
            }
        }
    }
    Ok(fds)
}

/// Spawn a new thread that will run a test implementation of the ProcessAccessor
/// protocol.
/// The test implementation starts with an empty fd table, and updates it depending
/// on the client calls. The thread will stop when the client is disconnected.
/// This function will then return the current fd table at that point.
fn spawn_new_process_accessor_thread(
    server_end: ServerEnd<fbinder::ProcessAccessorMarker>,
) -> std::thread::JoinHandle<Result<TestFdTable, anyhow::Error>> {
    std::thread::spawn(move || {
        let mut executor = LocalExecutor::default();
        executor.run_singlethreaded(run_process_accessor(server_end))
    })
}

#[allow(dead_code)]
fn apply_writes(ioctl_writes: Vec<fbinder::IoctlReadWrite>, vmo: &zx::Vmo) {
    for ioctl_write in ioctl_writes.iter() {
        // SAFETY This is required to emulate the scattered writes for tests.
        #[allow(
            clippy::undocumented_unsafe_blocks,
            reason = "Force documented unsafe blocks in Starnix"
        )]
        unsafe {
            vmo.read_raw(
                ioctl_write.address as *mut u8,
                ioctl_write.length as usize,
                ioctl_write.offset,
            )
            .expect("read_raw")
        }
    }
}

#[::fuchsia::test]
async fn remote_binder_task() {
    const VECTOR_SIZE: usize = 128 * 1024 * 1024;
    const_assert!(VECTOR_SIZE > fbinder::MAX_WRITE_BYTES as usize);
    const SMALL_SIZE: usize = 128;
    const_assert!(SMALL_SIZE <= fbinder::MAX_WRITE_BYTES as usize);
    let (process_accessor_client_end, process_accessor_server_end) =
        create_endpoints::<fbinder::ProcessAccessorMarker>();

    let process_accessor_thread = spawn_new_process_accessor_thread(process_accessor_server_end);

    let process_accessor =
        fbinder::ProcessAccessorSynchronousProxy::new(process_accessor_client_end.into_channel());

    spawn_kernel_and_run(async |task| {
        let process = fuchsia_runtime::process_self()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .expect("process");
        let remote_creds = Credentials::root();
        let remote_binder_task =
            Arc::new(RemoteResourceAccessor { process_accessor, process, remote_creds });
        let mut vector = Vec::with_capacity(VECTOR_SIZE);
        for i in 0..VECTOR_SIZE {
            vector.push((i & 255) as u8);
        }
        let remote_ioctl = RemoteIoctl {
            ioctl_writes: Cell::new(Vec::new()),
            ioctl_reads: Vec::new(),
            vmo: zx::Vmo::create(VECTOR_SIZE as u64).expect("Vmo::create"),
        };
        let remote_memory_accessor = RemoteMemoryAccessor {
            remote_resource_accessor: remote_binder_task.clone(),
            remote_ioctl: &remote_ioctl,
        };
        let other_vector = remote_memory_accessor
            .read_memory_to_vec((vector.as_ptr() as u64).into(), VECTOR_SIZE)
            .expect("read_memory");
        assert_eq!(vector[1], 1);
        assert_eq!(vector, other_vector);
        vector.fill(0);
        remote_memory_accessor
            .write_memory((vector.as_ptr() as u64).into(), &other_vector)
            .expect("write_memory");
        apply_writes(remote_ioctl.ioctl_writes.take(), &remote_ioctl.vmo);
        assert_eq!(vector[1], 1);
        assert_eq!(vector, other_vector);
        vector.fill(0);
        remote_memory_accessor
            .write_memory((vector.as_ptr() as u64).into(), &other_vector[..SMALL_SIZE])
            .expect("write_memory");
        apply_writes(remote_ioctl.ioctl_writes.take(), &remote_ioctl.vmo);
        assert_eq!(vector[1], 1);
        assert_eq!(vector[..SMALL_SIZE], other_vector[..SMALL_SIZE]);

        // Do one more write than there is space for. The last write should then use the
        // ProcessAccessor to write to the address.
        vector.fill(0);
        for _ in 0..=fbinder::MAX_IOCTL_WRITE_COUNT {
            remote_memory_accessor
                .write_memory((vector.as_ptr() as u64).into(), &other_vector[..SMALL_SIZE])
                .expect("write_memory");
        }
        assert_eq!(remote_ioctl.ioctl_writes.take().len(), fbinder::MAX_IOCTL_WRITE_COUNT as usize);
        assert_eq!(vector[1], 1);
        assert_eq!(vector[..SMALL_SIZE], other_vector[..SMALL_SIZE]);

        let mut files = vec![
            (new_null_file(&task, OpenFlags::RDONLY), FdFlags::empty()),
            (new_null_file(&task, OpenFlags::WRONLY), FdFlags::empty()),
        ];
        // Add more files to force chunking of requests.
        for _ in 0..fbinder::MAX_REQUEST_COUNT {
            files.push((new_null_file(&task, OpenFlags::RDWR), FdFlags::empty()));
        }
        let fds = remote_binder_task
            .add_files_with_flags(&task, files, &mut |_| {})
            .expect("add_files_with_flags");
        for (i, fd) in fds.iter().enumerate() {
            assert_eq!(fd.raw(), i as i32);
        }

        assert_eq!(remote_binder_task.close_files(vec![fds[1]]), Ok(()));
        let (handle, flags) = remote_binder_task
            .get_files_with_flags(&task, vec![fds[0]])
            .expect("get_files_with_flags")
            .pop()
            .expect("pop");
        assert_eq!(flags, FdFlags::empty());
        assert_eq!(handle.flags(), OpenFlags::RDONLY);

        assert_eq!(
            remote_binder_task
                .get_files_with_flags(&task, vec![FdNumber::from_raw(1000)])
                .expect_err("bad fd"),
            errno!(EBADF)
        );

        std::mem::drop(remote_memory_accessor);
        std::mem::drop(remote_binder_task);
        let fds = process_accessor_thread.join().expect("join").expect("fds");
        // Close and get requests both remove file descriptors.
        assert_eq!(fds.len(), fbinder::MAX_REQUEST_COUNT as usize);
    })
    .await;
}

#[::fuchsia::test]
async fn remote_binder_composite_file_descriptors() {
    let (process_accessor_client_end, process_accessor_server_end) =
        create_endpoints::<fbinder::ProcessAccessorMarker>();

    let process_accessor_thread = spawn_new_process_accessor_thread(process_accessor_server_end);

    let process_accessor =
        fbinder::ProcessAccessorSynchronousProxy::new(process_accessor_client_end.into_channel());

    spawn_kernel_and_run(async |task| {
        let process = fuchsia_runtime::process_self()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .expect("process");
        let remote_creds = Credentials::root();
        let remote_binder_task =
            Arc::new(RemoteResourceAccessor { process_accessor, process, remote_creds });

        let sync_file = SyncFile::new_file(
            &task,
            [0; 32],
            SyncFence {
                sync_points: vec![
                    SyncPoint::new(Timeline::Hwc, zx::Counter::create()),
                    SyncPoint::new(Timeline::Hwc, zx::Counter::create()),
                ],
            },
        )
        .expect("new_file");

        let files = vec![(sync_file, FdFlags::empty())];
        let fds = remote_binder_task
            .add_files_with_flags(&task, files, &mut |_| {})
            .expect("add_files_with_flags");
        assert_eq!(fds.len(), 1);

        // TODO(https://fxbug.dev/481167098): Support composite file descriptors.
        assert_eq!(
            remote_binder_task
                .get_files_with_flags(&task, vec![fds[0]])
                .expect_err("get_files_with_flags should fail for composite file descriptors"),
            errno!(EBADFD)
        );

        std::mem::drop(remote_binder_task);
        let fds = process_accessor_thread.join().expect("join").expect("fds");
        // Close and get requests both remove file descriptors.
        assert_eq!(fds.len(), 0);
    })
    .await;
}

#[::fuchsia::test]
async fn remote_binder_composite_file_descriptors_over_max_handle_count() {
    let (process_accessor_client_end, process_accessor_server_end) =
        create_endpoints::<fbinder::ProcessAccessorMarker>();

    let process_accessor_thread = spawn_new_process_accessor_thread(process_accessor_server_end);

    let process_accessor =
        fbinder::ProcessAccessorSynchronousProxy::new(process_accessor_client_end.into_channel());

    spawn_kernel_and_run(async |task| {
        let process = fuchsia_runtime::process_self()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .expect("process");
        let remote_creds = Credentials::root();
        let remote_binder_task =
            Arc::new(RemoteResourceAccessor { process_accessor, process, remote_creds });

        let max_handles = fbinder::MAX_HANDLE_COUNT as usize;
        let sync_points: Vec<SyncPoint> = (0..(max_handles + 1))
            .map(|_| SyncPoint::new(Timeline::Hwc, zx::Counter::create()))
            .collect();
        let sync_file =
            SyncFile::new_file(&task, [0; 32], SyncFence { sync_points: sync_points.clone() })
                .expect("new_file");

        // Transferring a fence with > MAX_HANDLE_COUNT pending sync points over Binder must
        // succeed, and sending the same SyncFile twice reuses the cached aggregated counter.
        let fds1 = remote_binder_task
            .add_files_with_flags(&task, vec![(sync_file.clone(), FdFlags::empty())], &mut |_| {})
            .expect("first add_files_with_flags");
        let fds2 = remote_binder_task
            .add_files_with_flags(&task, vec![(sync_file, FdFlags::empty())], &mut |_| {})
            .expect("second add_files_with_flags");
        assert_eq!(fds1.len(), 1);
        assert_eq!(fds2.len(), 1);

        std::mem::drop(remote_binder_task);
        let mut remote_fds = process_accessor_thread.join().expect("join").expect("fds");
        assert_eq!(remote_fds.len(), 2);

        let file_handle1 = remote_fds.remove(&fds1[0].raw()).expect("first remote file handle");
        let file_handle2 = remote_fds.remove(&fds2[0].raw()).expect("second remote file handle");
        assert!(file_handle1.handle.is_none());
        assert!(file_handle2.handle.is_none());

        let mut bag1 = file_handle1.bag.expect("first bag");
        let bag2 = file_handle2.bag.expect("second bag");
        assert!(!bag1.is_empty() && bag1.len() <= max_handles);
        assert_eq!(bag1.len(), 1);
        assert_eq!(bag2.len(), 1);
        assert_eq!(bag1[0].koid().unwrap(), bag2[0].koid().unwrap());

        let agg_counter = zx::Counter::from(bag1.remove(0));

        // Signal all but the last input counter; the transferred counter stays unsignaled.
        for (idx, sp) in sync_points.iter().take(max_handles).enumerate() {
            sp.counter.write((idx as i64) + 100).expect("counter write");
            sp.counter
                .signal(zx::Signals::empty(), zx::Signals::COUNTER_SIGNALED)
                .expect("counter signal");
        }
        assert_eq!(
            agg_counter
                .wait_one(zx::Signals::COUNTER_SIGNALED, zx::MonotonicInstant::ZERO)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );

        // Signaling the final input counter signals the transferred bag counter with the max
        // timestamp.
        let final_ts = 55_555i64;
        sync_points[max_handles].counter.write(final_ts).expect("final counter write");
        sync_points[max_handles]
            .counter
            .signal(zx::Signals::empty(), zx::Signals::COUNTER_SIGNALED)
            .expect("final counter signal");
        fasync::OnSignals::new(&agg_counter, zx::Signals::COUNTER_SIGNALED)
            .await
            .expect("transferred aggregated counter signaled");
        assert_eq!(agg_counter.read().unwrap(), final_ts);
    })
    .await;
}
