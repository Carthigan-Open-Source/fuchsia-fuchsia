// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "256"]

use arbitrary::Arbitrary;
use fuchsia_async as fasync;
use fuzz::fuzz;
use starnix_core::mm::{MemoryAccessor, MemoryAccessorExt, PAGE_SIZE};
use starnix_core::task::CurrentTask;
use starnix_core::testing::{map_memory_anywhere, spawn_kernel_and_run};
use starnix_core::vfs::syscalls::sys_pwrite64;
use starnix_core::vfs::{FdFlags, FileHandle, FileObject};
use starnix_modules_device_mapper::{create_device_mapper, device_mapper_init};
use starnix_syscalls::SyscallArg;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::file_mode::mode;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::{
    DM_DEV_CREATE, DM_DEV_REMOVE, DM_DEV_STATUS, DM_DEV_SUSPEND, DM_READONLY_FLAG, DM_TABLE_LOAD,
    DM_TABLE_STATUS, DM_VERSION_MAJOR, c_char, uapi,
};
use std::sync::{LazyLock, Mutex, mpsc};
use zerocopy::IntoBytes;

#[derive(Arbitrary, Debug, Clone)]
struct FuzzTargetSpec {
    sector_start: u64,
    length: u64,
    target_kind: u8,
    custom_target_type: [u8; 16],
    override_next: Option<u32>,
    param_mode: u8,
    data_block_size: u32,
    hash_block_size: u32,
    num_data_blocks: u32,
    hash_start_block: u32,
    use_sha512: bool,
    opt_arg_count: u8,
    raw_params: Vec<u8>,
}

#[derive(Arbitrary, Debug, Clone)]
struct FuzzDmInput {
    data_start_override: Option<u32>,
    data_size_override: Option<u32>,
    target_count_override: Option<u32>,
    flags: u32,
    targets: Vec<FuzzTargetSpec>,
}

struct DmHarness {
    dm_file: FileHandle,
    buf_addr: UserAddress,
}

static WORKER: LazyLock<mpsc::SyncSender<(FuzzDmInput, mpsc::SyncSender<()>)>> =
    LazyLock::new(|| {
        let (tx, rx) = mpsc::sync_channel::<(FuzzDmInput, mpsc::SyncSender<()>)>(0);
        let rx = Mutex::new(rx);
        std::thread::spawn(move || {
            let mut exec = fasync::LocalExecutor::default();
            exec.run_singlethreaded(spawn_kernel_and_run(async move |current_task| {
                let harness = setup_dm_harness(current_task);
                while let Ok((input, done_tx)) = rx.lock().unwrap().recv() {
                    run_dm_case(current_task, &harness, input);
                    let _ = done_tx.send(());
                }
            }));
        });
        tx
    });

fn setup_dm_harness(current_task: &mut CurrentTask) -> DmHarness {
    device_mapper_init(current_task.kernel()).expect("device_mapper_init");
    let root = current_task.lookup_path_from_root("/".into()).expect("lookup /");
    root.create_node(current_task, "dev".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
        .expect("mkdir /dev");
    let dev_dir = current_task.lookup_path_from_root("/dev".into()).expect("lookup /dev");
    let loop0_node = dev_dir
        .create_node(current_task, "loop0".into(), mode!(IFREG, 0o644), DeviceId::NONE)
        .expect("create /dev/loop0");

    let buf_addr = map_memory_anywhere(current_task, (*PAGE_SIZE) * 4);
    current_task.write_memory(buf_addr, &[0u8; 8192]).expect("zero scratch");
    let loop0_file = loop0_node.open(current_task, OpenFlags::RDWR).expect("open loop0");
    let loop0_fd = current_task.add_file(loop0_file, FdFlags::empty()).expect("add loop0_fd");
    let _ = sys_pwrite64(current_task, loop0_fd, buf_addr, 8192, 0);

    let dm_ctrl_node = dev_dir
        .create_node(current_task, "dm-ctrl".into(), mode!(IFCHR, 0o600), DeviceId::NONE)
        .expect("create dm-ctrl");
    let ops = create_device_mapper(current_task, DeviceId::NONE, &dm_ctrl_node, OpenFlags::RDWR)
        .expect("create_device_mapper");
    let dm_file =
        FileObject::new(current_task, ops, dm_ctrl_node, OpenFlags::RDWR).expect("dm FileObject");
    DmHarness { dm_file, buf_addr }
}

fn make_dm_name(dst: &mut [c_char; 128], name: &[u8]) {
    for (d, &s) in dst.iter_mut().zip(name.iter()) {
        *d = s as c_char;
    }
}

fn run_dm_case(current_task: &mut CurrentTask, harness: &DmHarness, input: FuzzDmInput) {
    let mut create_io = uapi::dm_ioctl {
        version: [DM_VERSION_MAJOR, 0, 0],
        data_size: std::mem::size_of::<uapi::dm_ioctl>() as u32,
        data_start: std::mem::size_of::<uapi::dm_ioctl>() as u32,
        ..Default::default()
    };
    make_dm_name(&mut create_io.name, b"fuzzdev\0");
    current_task
        .write_object(UserRef::new(harness.buf_addr), &create_io)
        .expect("write create dm_ioctl");
    let _ = harness.dm_file.ioctl(
        current_task,
        DM_DEV_CREATE,
        SyscallArg::from(harness.buf_addr.ptr() as u64),
    );

    let mut payload = Vec::new();
    let specs_to_emit = input.targets.iter().take(4).collect::<Vec<_>>();
    for t in &specs_to_emit {
        let mut target_type = [0 as c_char; 16];
        let kind_bytes: &[u8] = match t.target_kind % 5 {
            0 => b"verity\0",
            1 => b"linear\0",
            2 => b"crypt\0",
            3 => b"error\0",
            _ => &t.custom_target_type,
        };
        for (d, &s) in target_type.iter_mut().zip(kind_bytes.iter()) {
            *d = s as c_char;
        }

        let mut param_bytes = match t.param_mode % 3 {
            0 => {
                let alg = if t.use_sha512 { "sha512" } else { "sha256" };
                let digest = if t.use_sha512 { "00".repeat(64) } else { "00".repeat(32) };
                let mut s = format!(
                    "1 /dev/loop0 /dev/loop0 {} {} {} {} {} {} 00",
                    t.data_block_size,
                    t.hash_block_size,
                    t.num_data_blocks % 64,
                    t.hash_start_block % 16,
                    alg,
                    digest
                );
                if t.opt_arg_count > 0 {
                    s.push_str(&format!(" {}", t.opt_arg_count % 4));
                    s.push_str(" ignore_zero_blocks");
                }
                let mut b = s.into_bytes();
                b.push(0);
                b
            }
            1 => {
                let mut b: Vec<u8> =
                    t.raw_params.iter().copied().filter(|&c| c != 0).take(160).collect();
                b.push(0);
                b
            }
            _ => t.raw_params.iter().copied().take(160).collect(),
        };
        while param_bytes.len() % 8 != 0 {
            param_bytes.push(0);
        }

        let natural_next = (std::mem::size_of::<uapi::dm_target_spec>() + param_bytes.len()) as u32;
        let spec = uapi::dm_target_spec {
            sector_start: t.sector_start,
            length: t.length,
            status: 0,
            next: t.override_next.unwrap_or(natural_next),
            target_type,
        };
        payload.extend_from_slice(spec.as_bytes());
        payload.extend_from_slice(&param_bytes);
    }

    if payload.len() <= 8192 {
        let hdr_size = std::mem::size_of::<uapi::dm_ioctl>() as u32;
        let natural_total = hdr_size + payload.len() as u32;
        let mut load_io = uapi::dm_ioctl {
            version: [DM_VERSION_MAJOR, 0, 0],
            data_size: input.data_size_override.unwrap_or(natural_total).min(12288),
            data_start: input.data_start_override.unwrap_or(hdr_size).min(12288),
            target_count: input.target_count_override.unwrap_or(specs_to_emit.len() as u32),
            flags: input.flags | DM_READONLY_FLAG,
            ..Default::default()
        };
        make_dm_name(&mut load_io.name, b"fuzzdev\0");

        let mut full = Vec::with_capacity(hdr_size as usize + payload.len());
        full.extend_from_slice(load_io.as_bytes());
        full.extend_from_slice(&payload);
        current_task.write_memory(harness.buf_addr, &full).expect("write load buffer");

        let _ = harness.dm_file.ioctl(
            current_task,
            DM_TABLE_LOAD,
            SyscallArg::from(harness.buf_addr.ptr() as u64),
        );

        // Also exercise DM_DEV_SUSPEND (activate), DM_DEV_STATUS, and DM_TABLE_STATUS.
        let mut status_io = uapi::dm_ioctl {
            version: [DM_VERSION_MAJOR, 0, 0],
            data_size: 4096,
            data_start: hdr_size,
            flags: DM_READONLY_FLAG,
            ..Default::default()
        };
        make_dm_name(&mut status_io.name, b"fuzzdev\0");
        current_task
            .write_object(UserRef::new(harness.buf_addr), &status_io)
            .expect("write status dm_ioctl");
        let _ = harness.dm_file.ioctl(
            current_task,
            DM_DEV_SUSPEND,
            SyscallArg::from(harness.buf_addr.ptr() as u64),
        );
        current_task
            .write_object(UserRef::new(harness.buf_addr), &status_io)
            .expect("write status dm_ioctl");
        let _ = harness.dm_file.ioctl(
            current_task,
            DM_DEV_STATUS,
            SyscallArg::from(harness.buf_addr.ptr() as u64),
        );
        current_task
            .write_object(UserRef::new(harness.buf_addr), &status_io)
            .expect("write table status dm_ioctl");
        let _ = harness.dm_file.ioctl(
            current_task,
            DM_TABLE_STATUS,
            SyscallArg::from(harness.buf_addr.ptr() as u64),
        );
    }

    // Always remove fuzzdev to reset state cleanly for the next iteration.
    let mut rm_io = uapi::dm_ioctl {
        version: [DM_VERSION_MAJOR, 0, 0],
        data_size: std::mem::size_of::<uapi::dm_ioctl>() as u32,
        data_start: std::mem::size_of::<uapi::dm_ioctl>() as u32,
        ..Default::default()
    };
    make_dm_name(&mut rm_io.name, b"fuzzdev\0");
    current_task
        .write_object(UserRef::new(harness.buf_addr), &rm_io)
        .expect("write remove dm_ioctl");
    let _ = harness.dm_file.ioctl(
        current_task,
        DM_DEV_REMOVE,
        SyscallArg::from(harness.buf_addr.ptr() as u64),
    );
    current_task.trigger_delayed_releaser();
}

#[fuzz]
fn fuzz_device_mapper(input: FuzzDmInput) {
    let (done_tx, done_rx) = mpsc::sync_channel(0);
    WORKER.send((input, done_tx)).expect("dm worker panicked during previous input");
    done_rx.recv().expect("dm worker panicked on current input");
}
