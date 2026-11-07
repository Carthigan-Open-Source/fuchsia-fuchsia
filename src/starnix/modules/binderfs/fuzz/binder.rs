// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "256"]

use arbitrary::Arbitrary;
use fuchsia_async as fasync;
use fuzz::fuzz;
use starnix_core::mm::syscalls::{do_mmap, sys_munmap};
use starnix_core::mm::{MemoryAccessor, MemoryAccessorExt, PAGE_SIZE};
use starnix_core::task::CurrentTask;
use starnix_core::testing::{
    AutoReleasableTask, create_task, map_memory_anywhere, spawn_kernel_and_run,
};
use starnix_core::vfs::syscalls::sys_close;
use starnix_core::vfs::{FdFlags, FdNumber, FileSystemOptions, NamespaceNode, WhatToMount};
use starnix_modules_binderfs::BinderFs;
use starnix_syscalls::SyscallArg;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::file_mode::mode;
use starnix_uapi::mount_flags::MountpointFlags;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::union::struct_with_union_into_bytes;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::{
    BINDER_BUFFER_FLAG_HAS_PARENT, BINDER_SET_CONTEXT_MGR, BINDER_TYPE_BINDER, BINDER_TYPE_FD,
    BINDER_TYPE_FDA, BINDER_TYPE_HANDLE, BINDER_TYPE_PTR, BINDER_WRITE_READ, MAP_SHARED, PROT_READ,
    binder_buffer_object, binder_driver_command_protocol_BC_TRANSACTION_SG, binder_fd_array_object,
    binder_fd_object, binder_object_header, binder_transaction_data_sg, binder_uintptr_t,
    binder_write_read, flat_binder_object, transaction_flags_TF_ONE_WAY,
};
use std::sync::{LazyLock, Mutex, mpsc};
use zerocopy::IntoBytes;

const BINDER_VMO_LEN: usize = 128 * 1024;

#[derive(Arbitrary, Debug, Clone)]
enum FuzzBinderObj {
    Ptr {
        has_parent: bool,
        use_mapped_buf: bool,
        raw_buf: u64,
        length: u16,
        parent: u8,
        parent_offset: u16,
        extra_flags: u32,
    },
    Fd {
        use_valid_fd: bool,
        raw_fd: u32,
        cookie: u64,
    },
    FdArray {
        num_fds: u8,
        parent: u8,
        parent_offset: u16,
    },
    Binder {
        flags: u32,
        weak_addr: u64,
        strong_addr: u64,
    },
    Handle {
        flags: u32,
        handle: u32,
        cookie: u64,
    },
    RawBytes([u8; 40]),
}

#[derive(Arbitrary, Debug, Clone)]
struct FuzzBinderInput {
    target_handle: u32,
    code: u32,
    extra_tx_flags: u32,
    objects: Vec<FuzzBinderObj>,
    offset_mode: u8,
    custom_offsets: Vec<u16>,
    sg_buf_override: Option<u16>,
    sg_payload: Vec<u8>,
}

struct BinderHarness {
    binder_node: NamespaceNode,
    ctx_task: AutoReleasableTask,
    scratch_addr: UserAddress,
    sg_src_addr: UserAddress,
    placeholder_fd: FdNumber,
}

static WORKER: LazyLock<mpsc::SyncSender<(FuzzBinderInput, mpsc::SyncSender<()>)>> =
    LazyLock::new(|| {
        let (tx, rx) = mpsc::sync_channel::<(FuzzBinderInput, mpsc::SyncSender<()>)>(0);
        let rx = Mutex::new(rx);
        std::thread::spawn(move || {
            let mut exec = fasync::LocalExecutor::default();
            exec.run_singlethreaded(spawn_kernel_and_run(async move |current_task| {
                let harness = setup_binder_harness(current_task);
                while let Ok((input, done_tx)) = rx.lock().unwrap().recv() {
                    run_binder_case(current_task, &harness, input);
                    let _ = done_tx.send(());
                }
            }));
        });
        tx
    });

fn setup_binder_harness(current_task: &mut CurrentTask) -> BinderHarness {
    let root = current_task.lookup_path_from_root("/".into()).expect("lookup /");
    root.create_node(current_task, "dev".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
        .expect("mkdir /dev");
    let dev = current_task.lookup_path_from_root("/dev".into()).expect("lookup /dev");
    dev.mount(
        WhatToMount::Fs(
            BinderFs::new_fs(current_task, FileSystemOptions::default()).expect("BinderFs::new_fs"),
        ),
        MountpointFlags::empty(),
    )
    .expect("mount binderfs");

    let binder_node =
        current_task.lookup_path_from_root("/dev/binder".into()).expect("lookup /dev/binder");

    let placeholder_node = root
        .create_node(current_task, "placeholder".into(), mode!(IFREG, 0o644), DeviceId::NONE)
        .expect("create /placeholder");
    let placeholder_file =
        placeholder_node.open(current_task, OpenFlags::RDONLY).expect("open /placeholder");
    let placeholder_fd =
        current_task.add_file(placeholder_file, FdFlags::empty()).expect("add placeholder_fd");

    let scratch_addr = map_memory_anywhere(current_task, (*PAGE_SIZE) * 4);
    let sg_src_addr = map_memory_anywhere(current_task, (*PAGE_SIZE) * 2);
    let ctx_task = create_task(current_task.kernel(), "binder-ctx-mgr");

    BinderHarness { binder_node, ctx_task, scratch_addr, sg_src_addr, placeholder_fd }
}

fn serialize_obj(
    obj: &FuzzBinderObj,
    sg_src_addr: UserAddress,
    placeholder_fd: FdNumber,
) -> (Vec<u8>, u64) {
    match obj {
        FuzzBinderObj::Ptr {
            has_parent,
            use_mapped_buf,
            raw_buf,
            length,
            parent,
            parent_offset,
            extra_flags,
        } => {
            let len = u64::from(*length % 512);
            let flags = if *has_parent {
                BINDER_BUFFER_FLAG_HAS_PARENT | extra_flags
            } else {
                *extra_flags
            };
            let buffer = if *use_mapped_buf { sg_src_addr.ptr() as u64 } else { *raw_buf };
            let bbo = binder_buffer_object {
                hdr: binder_object_header { type_: BINDER_TYPE_PTR },
                flags,
                buffer,
                length: len,
                parent: u64::from(*parent % 8),
                parent_offset: u64::from(*parent_offset % 512),
            };
            let aligned = (len + 7) & !7;
            (bbo.as_bytes().to_vec(), aligned)
        }
        FuzzBinderObj::Fd { use_valid_fd, raw_fd, cookie } => {
            let fd_val = if *use_valid_fd { placeholder_fd.raw() as u32 } else { *raw_fd };
            let bytes = struct_with_union_into_bytes!(binder_fd_object {
                hdr.type_: BINDER_TYPE_FD,
                pad_flags: 0,
                __bindgen_anon_1.fd: fd_val,
                cookie: *cookie,
            });
            (bytes.to_vec(), 0)
        }
        FuzzBinderObj::FdArray { num_fds, parent, parent_offset } => {
            let fda = binder_fd_array_object {
                hdr: binder_object_header { type_: BINDER_TYPE_FDA },
                pad: 0,
                num_fds: u64::from(*num_fds % 8),
                parent: u64::from(*parent % 8),
                parent_offset: u64::from(*parent_offset % 512),
            };
            (fda.as_bytes().to_vec(), 0)
        }
        FuzzBinderObj::Binder { flags, weak_addr, strong_addr } => {
            let bytes = struct_with_union_into_bytes!(flat_binder_object {
                hdr.type_: BINDER_TYPE_BINDER,
                flags: *flags,
                __bindgen_anon_1.binder: *weak_addr,
                cookie: *strong_addr,
            });
            (bytes.to_vec(), 0)
        }
        FuzzBinderObj::Handle { flags, handle, cookie } => {
            let bytes = struct_with_union_into_bytes!(flat_binder_object {
                hdr.type_: BINDER_TYPE_HANDLE,
                flags: *flags,
                __bindgen_anon_1.handle: *handle,
                cookie: *cookie,
            });
            (bytes.to_vec(), 0)
        }
        FuzzBinderObj::RawBytes(raw) => (raw.to_vec(), 0),
    }
}

fn run_binder_case(
    current_task: &mut CurrentTask,
    harness: &BinderHarness,
    input: FuzzBinderInput,
) {
    let Ok(ctx_file) =
        harness.binder_node.open(&harness.ctx_task, OpenFlags::RDWR | OpenFlags::NONBLOCK)
    else {
        return;
    };
    let Ok(ctx_fd) = harness.ctx_task.add_file(ctx_file.clone(), FdFlags::empty()) else {
        return;
    };
    let Ok(ctx_map) = do_mmap(
        &harness.ctx_task,
        UserAddress::NULL,
        BINDER_VMO_LEN,
        PROT_READ,
        MAP_SHARED,
        ctx_fd,
        0,
    ) else {
        let _ = sys_close(&harness.ctx_task, ctx_fd);
        return;
    };
    let _ = ctx_file.ioctl(&harness.ctx_task, BINDER_SET_CONTEXT_MGR, SyscallArg::from(0u64));

    let Ok(sender_file) =
        harness.binder_node.open(current_task, OpenFlags::RDWR | OpenFlags::NONBLOCK)
    else {
        let _ = sys_munmap(&harness.ctx_task, ctx_map, BINDER_VMO_LEN);
        let _ = sys_close(&harness.ctx_task, ctx_fd);
        return;
    };
    let Ok(sender_fd) = current_task.add_file(sender_file.clone(), FdFlags::empty()) else {
        let _ = sys_munmap(&harness.ctx_task, ctx_map, BINDER_VMO_LEN);
        let _ = sys_close(&harness.ctx_task, ctx_fd);
        return;
    };
    let Ok(sender_map) = do_mmap(
        current_task,
        UserAddress::NULL,
        BINDER_VMO_LEN,
        PROT_READ,
        MAP_SHARED,
        sender_fd,
        0,
    ) else {
        let _ = sys_close(current_task, sender_fd);
        let _ = sys_munmap(&harness.ctx_task, ctx_map, BINDER_VMO_LEN);
        let _ = sys_close(&harness.ctx_task, ctx_fd);
        return;
    };

    // Populate scatter-gather backing buffer in sender's address space.
    let mut sg_init = [0u8; 1024];
    let copy_len = input.sg_payload.len().min(sg_init.len());
    sg_init[..copy_len].copy_from_slice(&input.sg_payload[..copy_len]);
    // Also place placeholder valid FDs at the start of sg_src_addr so BINDER_TYPE_FDA can read them.
    if copy_len < 16 {
        let raw_fd_bytes = harness.placeholder_fd.raw().to_ne_bytes();
        sg_init[0..4].copy_from_slice(&raw_fd_bytes);
        sg_init[4..8].copy_from_slice(&raw_fd_bytes);
    }
    let _ = current_task.write_memory(harness.sg_src_addr, &sg_init);

    let mut tx_data = Vec::new();
    let mut natural_offsets: Vec<binder_uintptr_t> = Vec::new();
    let mut natural_sg_size: u64 = 0;

    for obj in input.objects.iter().take(8) {
        while tx_data.len() % 8 != 0 {
            tx_data.push(0);
        }
        let off = tx_data.len() as binder_uintptr_t;
        let (bytes, sg_needed) = serialize_obj(obj, harness.sg_src_addr, harness.placeholder_fd);
        tx_data.extend_from_slice(&bytes);
        natural_offsets.push(off);
        natural_sg_size = natural_sg_size.saturating_add(sg_needed);
    }

    let offsets: Vec<binder_uintptr_t> = match input.offset_mode % 5 {
        0 => natural_offsets,
        1 => {
            // Reversed / non-monotonic offsets!
            natural_offsets.into_iter().rev().collect()
        }
        2 => {
            // Duplicate / overlapping offsets (e.g., [0, 0, ...])!
            let mut dup = Vec::new();
            if let Some(&first) = natural_offsets.first() {
                dup.push(first);
                dup.push(first);
            }
            dup.extend(natural_offsets.into_iter().skip(1));
            dup
        }
        3 => {
            // Shifted overlapping offsets (offset + 8 inside an existing object)!
            let mut ov = natural_offsets.clone();
            if let Some(&first) = natural_offsets.first() {
                ov.push(first.saturating_add(8));
            }
            ov
        }
        _ => input.custom_offsets.iter().take(12).map(|&o| binder_uintptr_t::from(o)).collect(),
    };

    if tx_data.len() <= 2048 {
        let data_addr = harness.scratch_addr;
        let offsets_addr = (harness.scratch_addr + 2048usize).unwrap();
        let write_buf_addr = (harness.scratch_addr + 3072usize).unwrap();
        let bwr_addr = (harness.scratch_addr + 3584usize).unwrap();

        let _ = current_task.write_memory(data_addr, &tx_data);
        let mut offsets_bytes = Vec::with_capacity(offsets.len() * 8);
        for off in &offsets {
            offsets_bytes.extend_from_slice(&off.to_ne_bytes());
        }
        let _ = current_task.write_memory(offsets_addr, &offsets_bytes);

        let target = if input.target_handle & 7 != 0 { 0 } else { input.target_handle };
        let flags = transaction_flags_TF_ONE_WAY | (input.extra_tx_flags & 0xff);
        let buffers_size = input
            .sg_buf_override
            .map(|v| if v & 1 == 0 { u64::from(v % 128) * 8 } else { u64::from(v % 1024) })
            .unwrap_or(natural_sg_size)
            .min(65536);

        let tx_sg_bytes = struct_with_union_into_bytes!(binder_transaction_data_sg {
            transaction_data.target.handle: target,
            transaction_data.cookie: 0,
            transaction_data.code: input.code,
            transaction_data.flags: flags,
            transaction_data.sender_pid: 0,
            transaction_data.sender_euid: 0,
            transaction_data.data_size: tx_data.len() as u64,
            transaction_data.offsets_size: offsets_bytes.len() as u64,
            transaction_data.data.ptr.buffer: data_addr.ptr() as u64,
            transaction_data.data.ptr.offsets: offsets_addr.ptr() as u64,
            buffers_size: buffers_size,
        });

        let mut cmd_stream = Vec::with_capacity(4 + tx_sg_bytes.len());
        cmd_stream
            .extend_from_slice(&binder_driver_command_protocol_BC_TRANSACTION_SG.to_ne_bytes());
        cmd_stream.extend_from_slice(&tx_sg_bytes);
        let _ = current_task.write_memory(write_buf_addr, &cmd_stream);

        let bwr = binder_write_read {
            write_size: cmd_stream.len() as u64,
            write_consumed: 0,
            write_buffer: write_buf_addr.ptr() as u64,
            read_size: 0,
            read_consumed: 0,
            read_buffer: 0,
        };
        let _ = current_task.write_object(UserRef::new(bwr_addr), &bwr);
        let _ = sender_file.ioctl(
            current_task,
            BINDER_WRITE_READ,
            SyscallArg::from(bwr_addr.ptr() as u64),
        );
    }

    let _ = sys_munmap(current_task, sender_map, BINDER_VMO_LEN);
    let _ = sys_close(current_task, sender_fd);
    let _ = sys_munmap(&harness.ctx_task, ctx_map, BINDER_VMO_LEN);
    let _ = sys_close(&harness.ctx_task, ctx_fd);
    // Clean up any duped FDs placed into ctx_task by BINDER_TYPE_FD / BINDER_TYPE_FDA.
    for raw in 0..32 {
        let _ = sys_close(&harness.ctx_task, FdNumber::from_raw(raw));
    }
    harness.ctx_task.trigger_delayed_releaser();
    current_task.trigger_delayed_releaser();
}

#[fuzz]
fn fuzz_binder(input: FuzzBinderInput) {
    let (done_tx, done_rx) = mpsc::sync_channel(0);
    WORKER.send((input, done_tx)).expect("binder worker panicked during previous input");
    done_rx.recv().expect("binder worker panicked on current input");
}
