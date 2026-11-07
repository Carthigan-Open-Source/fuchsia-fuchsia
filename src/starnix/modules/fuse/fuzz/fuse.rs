// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "256"]

use arbitrary::Arbitrary;
use fuchsia_async as fasync;
use fuzz::fuzz;
use starnix_core::task::CurrentTask;
use starnix_core::task::dynamic_thread_spawner::SpawnRequestBuilder;
use starnix_core::testing::spawn_kernel_and_run;
use starnix_core::vfs::buffers::{VecInputBuffer, VecOutputBuffer};
use starnix_core::vfs::fs_args::MountParams;
use starnix_core::vfs::syscalls::sys_close;
use starnix_core::vfs::{FdFlags, FileObject, FileSystemOptions, WhatToMount};
use starnix_modules_fuse::{new_fuse_fs, open_fuse_device};
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::file_mode::mode;
use starnix_uapi::mount_flags::MountpointFlags;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::uapi;
use starnix_uapi::union::struct_with_union_into_bytes;
use std::sync::{LazyLock, Mutex, mpsc};
use zerocopy::{FromBytes, IntoBytes};

#[derive(Arbitrary, Debug, Clone)]
enum FuseFuzzMode {
    RawInitExchange {
        read_buf_len: u16,
        out_len: u32,
        use_parsed_unique: bool,
        raw_unique: u64,
        error_choice: u8,
        raw_error: i32,
        payload: Vec<u8>,
    },
    WriteOpExchange {
        init_flags: u32,
        client_write_len: u8,
        daemon_write_read_len: u16,
        reply_error: i32,
    },
}

static WORKER: LazyLock<mpsc::SyncSender<(FuseFuzzMode, mpsc::SyncSender<()>)>> =
    LazyLock::new(|| {
        let (tx, rx) = mpsc::sync_channel::<(FuseFuzzMode, mpsc::SyncSender<()>)>(0);
        let rx = Mutex::new(rx);
        std::thread::spawn(move || {
            let mut exec = fasync::LocalExecutor::default();
            exec.run_singlethreaded(spawn_kernel_and_run(async move |current_task| {
                let root = current_task.lookup_path_from_root("/".into()).expect("lookup /");
                root.create_node(
                    current_task,
                    "dev_fuse".into(),
                    mode!(IFCHR, 0o666),
                    DeviceId::NONE,
                )
                .expect("create /dev_fuse");
                while let Ok((mode, done_tx)) = rx.lock().unwrap().recv() {
                    run_fuse_case(current_task, mode);
                    let _ = done_tx.send(());
                }
            }));
        });
        tx
    });

fn open_dev_fuse_and_mount(
    current_task: &mut CurrentTask,
) -> Option<(
    starnix_core::vfs::FdNumber,
    starnix_core::vfs::FileHandle,
    starnix_core::vfs::FileSystemHandle,
)> {
    let dev_node = current_task.lookup_path_from_root("/dev_fuse".into()).ok()?;
    let ops = open_fuse_device(
        current_task,
        DeviceId::NONE,
        &dev_node,
        OpenFlags::RDWR | OpenFlags::NONBLOCK,
    )
    .ok()?;
    let dev_file =
        FileObject::new(current_task, ops, dev_node, OpenFlags::RDWR | OpenFlags::NONBLOCK).ok()?;
    let fd = current_task.add_file(dev_file.clone(), FdFlags::empty()).ok()?;

    let opts_str = format!("fd={},rootmode=40755,user_id=0,group_id=0", fd.raw());
    let Ok(params) = MountParams::parse(opts_str.as_bytes().into()) else {
        let _ = sys_close(current_task, fd);
        return None;
    };
    let fs_opts = FileSystemOptions { params, ..Default::default() };
    let Ok(fs) = new_fuse_fs(current_task, fs_opts) else {
        let _ = sys_close(current_task, fd);
        return None;
    };
    Some((fd, dev_file, fs))
}

fn run_fuse_case(current_task: &mut CurrentTask, mode: FuseFuzzMode) {
    let Some((fd, dev_file, fs)) = open_dev_fuse_and_mount(current_task) else {
        return;
    };
    let mut fs = Some(fs);

    match mode {
        FuseFuzzMode::RawInitExchange {
            read_buf_len,
            out_len,
            use_parsed_unique,
            raw_unique,
            error_choice,
            raw_error,
            payload,
        } => {
            let mut out_buf = VecOutputBuffer::new(usize::from(read_buf_len % 512));
            let _ = dev_file.read(current_task, &mut out_buf);
            let read_bytes: Vec<u8> = out_buf.into();
            let parsed_unique = uapi::fuse_in_header::read_from_prefix(&read_bytes)
                .map(|(h, _)| h.unique)
                .unwrap_or(1);

            let error = match error_choice % 5 {
                0 => i32::MIN,
                1 => -22,
                2 => 0,
                3 => 1,
                _ => raw_error,
            };
            let unique = if use_parsed_unique { parsed_unique } else { raw_unique };
            let capped_payload: Vec<u8> = payload.into_iter().take(256).collect();
            let computed_len =
                (std::mem::size_of::<uapi::fuse_out_header>() + capped_payload.len()) as u32;
            let header = uapi::fuse_out_header {
                len: if out_len & 1 == 0 { computed_len } else { out_len },
                error,
                unique,
            };
            let mut reply = Vec::with_capacity(16 + capped_payload.len());
            reply.extend_from_slice(header.as_bytes());
            reply.extend_from_slice(&capped_payload);
            let mut in_buf = VecInputBuffer::from(reply);
            let _ = dev_file.write(current_task, &mut in_buf);
        }
        FuseFuzzMode::WriteOpExchange {
            init_flags,
            client_write_len,
            daemon_write_read_len,
            reply_error,
        } => {
            // 1. Read FUSE_INIT and reply with valid fuse_init_out.
            let mut init_buf = VecOutputBuffer::new(256);
            if dev_file.read(current_task, &mut init_buf).is_ok() {
                let init_bytes: Vec<u8> = init_buf.into();
                if let Ok((in_hdr, _)) = uapi::fuse_in_header::read_from_prefix(&init_bytes) {
                    let init_out = uapi::fuse_init_out {
                        major: uapi::FUSE_KERNEL_VERSION,
                        minor: uapi::FUSE_KERNEL_MINOR_VERSION,
                        max_readahead: 4096,
                        flags: init_flags & 0x3f,
                        max_background: 16,
                        congestion_threshold: 12,
                        max_write: 4096,
                        time_gran: 1,
                        max_pages: 32,
                        map_alignment: 0,
                        flags2: 0,
                        max_stack_depth: 0,
                        unused: [0; 6],
                    };
                    let out_hdr = uapi::fuse_out_header {
                        len: (std::mem::size_of::<uapi::fuse_out_header>()
                            + std::mem::size_of::<uapi::fuse_init_out>())
                            as u32,
                        error: 0,
                        unique: in_hdr.unique,
                    };
                    let mut reply = Vec::new();
                    reply.extend_from_slice(out_hdr.as_bytes());
                    reply.extend_from_slice(init_out.as_bytes());
                    let _ = dev_file.write(current_task, &mut VecInputBuffer::from(reply));
                }
            }

            // 2. Mount fs onto temporary dir /mnt_fuse, spawn client doing lookup + open + write.
            let root = current_task.lookup_path_from_root("/".into()).expect("lookup /");
            let _ = root.create_node(
                current_task,
                "mnt_fuse".into(),
                mode!(IFDIR, 0o755),
                DeviceId::NONE,
            );
            if let Ok(mnt_dir) = current_task.lookup_path_from_root("/mnt_fuse".into()) {
                if mnt_dir
                    .mount(WhatToMount::Fs(fs.take().unwrap()), MountpointFlags::empty())
                    .is_ok()
                {
                    let write_bytes = vec![0x5au8; usize::from(client_write_len % 128).max(1)];
                    let (join_client, req) = SpawnRequestBuilder::new()
                        .with_debug_name("fuse-fuzz-client")
                        .with_sync_closure(move |client_task| {
                            if let Ok(node) =
                                client_task.lookup_path_from_root("/mnt_fuse/file".into())
                            {
                                if let Ok(f) = node.open(client_task, OpenFlags::WRONLY) {
                                    let mut ibuf = VecInputBuffer::from(write_bytes);
                                    let _ = f.write(client_task, &mut ibuf);
                                }
                            }
                        })
                        .build_with_sync_result();
                    current_task.kernel().kthreads.spawner().spawn_from_request(req);

                    // Serve Lookup (opcode=1) -> Open (opcode=14) -> Write (opcode=16).
                    let mut step = 0usize;
                    for _attempt in 0..32 {
                        let buf_cap =
                            if step >= 2 { usize::from(daemon_write_read_len % 256) } else { 256 };
                        let mut rbuf = VecOutputBuffer::new(buf_cap);
                        match dev_file.read(current_task, &mut rbuf) {
                            Ok(_) => {
                                step += 1;
                                let raw: Vec<u8> = rbuf.into();
                                if let Ok((hdr, _)) = uapi::fuse_in_header::read_from_prefix(&raw) {
                                    if hdr.opcode == uapi::fuse_opcode_FUSE_LOOKUP {
                                        let entry_out = uapi::fuse_entry_out {
                                            nodeid: 2,
                                            generation: 1,
                                            entry_valid: 60,
                                            attr_valid: 60,
                                            attr: uapi::fuse_attr {
                                                ino: 2,
                                                size: 1024,
                                                mode: mode!(IFREG, 0o666).bits(),
                                                nlink: 1,
                                                ..Default::default()
                                            },
                                            ..Default::default()
                                        };
                                        let out_hdr = uapi::fuse_out_header {
                                            len: (std::mem::size_of::<uapi::fuse_out_header>()
                                                + std::mem::size_of::<uapi::fuse_entry_out>())
                                                as u32,
                                            error: 0,
                                            unique: hdr.unique,
                                        };
                                        let mut rep = Vec::new();
                                        rep.extend_from_slice(out_hdr.as_bytes());
                                        rep.extend_from_slice(entry_out.as_bytes());
                                        let _ = dev_file
                                            .write(current_task, &mut VecInputBuffer::from(rep));
                                    } else if hdr.opcode == uapi::fuse_opcode_FUSE_OPEN {
                                        let open_out_bytes = struct_with_union_into_bytes!(uapi::fuse_open_out {
                                            fh: 7,
                                            open_flags: 0,
                                            __bindgen_anon_1.backing_id: 0,
                                        });
                                        let out_hdr = uapi::fuse_out_header {
                                            len: (std::mem::size_of::<uapi::fuse_out_header>()
                                                + open_out_bytes.len())
                                                as u32,
                                            error: 0,
                                            unique: hdr.unique,
                                        };
                                        let mut rep = Vec::new();
                                        rep.extend_from_slice(out_hdr.as_bytes());
                                        rep.extend_from_slice(&open_out_bytes);
                                        let _ = dev_file
                                            .write(current_task, &mut VecInputBuffer::from(rep));
                                    } else {
                                        let out_hdr = uapi::fuse_out_header {
                                            len: std::mem::size_of::<uapi::fuse_out_header>()
                                                as u32,
                                            error: reply_error,
                                            unique: hdr.unique,
                                        };
                                        let _ = dev_file.write(
                                            current_task,
                                            &mut VecInputBuffer::from(out_hdr.as_bytes().to_vec()),
                                        );
                                        break;
                                    }
                                }
                                if step >= 8 {
                                    break;
                                }
                            }
                            Err(e) if e == starnix_uapi::errors::EAGAIN => {
                                std::thread::yield_now();
                            }
                            Err(_) => break,
                        }
                    }

                    // Unmount /mnt_fuse and flush delayed FileObject release BEFORE joining client
                    // so `FuseFs::unmount` / `DevFuse::close` disconnects the session and wakes
                    // any client blocked on an unanswered FUSE operation.
                    if let Ok(mounted) = current_task.lookup_path_from_root("/mnt_fuse".into()) {
                        let _ = mounted.unmount(starnix_uapi::unmount_flags::UnmountFlags::DETACH);
                    }
                    let _ = sys_close(current_task, fd);
                    drop(dev_file);
                    current_task.trigger_delayed_releaser();
                    let _ = join_client();
                    current_task.trigger_delayed_releaser();
                    return;
                }
            }
        }
    }

    let _ = sys_close(current_task, fd);
    drop(dev_file);
    drop(fs);
    current_task.trigger_delayed_releaser();
}

#[fuzz]
fn fuzz_fuse(input: FuseFuzzMode) {
    let (done_tx, done_rx) = mpsc::sync_channel(0);
    WORKER.send((input, done_tx)).expect("fuse worker panicked during previous input");
    done_rx.recv().expect("fuse worker panicked on current input");
}
