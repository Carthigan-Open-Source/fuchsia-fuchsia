// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "256"]

use arbitrary::Arbitrary;
use fuchsia_async as fasync;
use fuzz::fuzz;
use starnix_core::mm::syscalls::sys_mprotect;
use starnix_core::mm::{MemoryAccessor, MemoryAccessorExt, PAGE_SIZE};
use starnix_core::task::CurrentTask;
use starnix_core::testing::{map_memory_anywhere, spawn_kernel_with_selinux_and_run};
use starnix_core::vfs::socket::syscalls::{
    MsgHdrPtr, sys_recvmsg, sys_sendmsg, sys_setsockopt, sys_socket, sys_socketpair,
};
use starnix_core::vfs::syscalls::{
    OffsetPtr, sys_close, sys_copy_file_range, sys_fcntl, sys_openat2, sys_pread64, sys_pwrite64,
};
use starnix_core::vfs::{FdNumber, FileSystemOptions, NamespaceNode, SymlinkTarget, WhatToMount};
use starnix_modules_procfs::proc_fs;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::file_mode::mode;
use starnix_uapi::mount_flags::MountpointFlags;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::{UserAddress, UserCString, UserRef};
use starnix_uapi::{
    AF_NETLINK, AF_UNIX, F_GETLK, F_SETLK, F_UNLCK, F_WRLCK, NETLINK_AUDIT, NETLINK_KOBJECT_UEVENT,
    O_NOFOLLOW, O_PATH, O_RDONLY, PROT_NONE, PROT_READ, PROT_WRITE, RESOLVE_BENEATH,
    RESOLVE_CACHED, RESOLVE_IN_ROOT, RESOLVE_NO_MAGICLINKS, RESOLVE_NO_SYMLINKS, RESOLVE_NO_XDEV,
    SCM_CREDENTIALS, SCM_RIGHTS, SO_RCVBUF, SO_RCVBUFFORCE, SO_SNDBUF, SO_SNDBUFFORCE, SOCK_DGRAM,
    SOCK_NONBLOCK, SOCK_RAW, SOL_SOCKET, cmsghdr, flock, iovec, msghdr, off_t, open_how,
};
use std::sync::{LazyLock, Mutex, mpsc};

const SEED_SELINUX_POLICY: &[u8] =
    include_bytes!("../../lib/selinux/testdata/micro_policies/security_server_tests_policy");

#[derive(Arbitrary, Debug, Clone)]
enum FuzzOp {
    Openat2 {
        path_choice: u8,
        custom_path: Vec<u8>,
        resolve_bits: u64,
        use_opath: bool,
        use_nofollow: bool,
        extra_how_bytes: u8,
    },
    PseudoFsPread {
        target_idx: u8,
        offset: i64,
        read_len: u16,
    },
    SocketCmsg {
        cmsg_len: u32,
        msg_controllen: u16,
        use_socket_level: bool,
        raw_cmsg_level: i32,
        cmsg_type_choice: u8,
        raw_cmsg_type: i32,
        guard_tail: bool,
        msg_flags: u32,
        payload_len: u8,
    },
    SockOpt {
        use_netlink: bool,
        netlink_generic: bool,
        opt_choice: u8,
        optval_u32: u32,
        optlen: u8,
    },
    RecordLocksAndCopy {
        l_type_wr: bool,
        l_whence: i16,
        l_start: i64,
        l_len: i64,
        copy_in_off: Option<i64>,
        copy_out_off: Option<i64>,
        copy_len: u16,
        copy_flags: u32,
    },
}

#[derive(Arbitrary, Debug, Clone)]
struct FuzzVfsInput {
    ops: Vec<FuzzOp>,
}

struct KernelHarnessState {
    scratch_addr: UserAddress,
    guard_region: UserAddress,
    sandbox_dir: NamespaceNode,
    sandbox_fd: FdNumber,
    regular_a_fd: FdNumber,
    regular_b_fd: FdNumber,
}

static WORKER: LazyLock<mpsc::SyncSender<(FuzzVfsInput, mpsc::SyncSender<()>)>> =
    LazyLock::new(|| {
        let (tx, rx) = mpsc::sync_channel::<(FuzzVfsInput, mpsc::SyncSender<()>)>(0);
        let rx = Mutex::new(rx);
        std::thread::spawn(move || {
            let mut exec = fasync::LocalExecutor::default();
            exec.run_singlethreaded(spawn_kernel_with_selinux_and_run(
                async move |current_task, security_server| {
                    security_server
                        .load_policy(SEED_SELINUX_POLICY.to_vec())
                        .expect("load seed SELinux policy");
                    let state = setup_harness(current_task);
                    while let Ok((input, done_tx)) = rx.lock().unwrap().recv() {
                        run_ops(current_task, &state, input);
                        let _ = done_tx.send(());
                    }
                },
            ));
        });
        tx
    });

fn setup_harness(current_task: &mut CurrentTask) -> KernelHarnessState {
    let page_size = *PAGE_SIZE;
    let scratch_addr = map_memory_anywhere(current_task, page_size * 4);
    let guard_region = map_memory_anywhere(current_task, page_size * 2);
    sys_mprotect(
        current_task,
        (guard_region + page_size as usize).unwrap(),
        page_size as usize,
        PROT_NONE,
    )
    .expect("mprotect guard page");

    let root = current_task.lookup_path_from_root("/".into()).expect("lookup /");

    // Mount procfs at /proc.
    root.create_node(current_task, "proc".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
        .expect("mkdir /proc");
    let proc_dir = current_task.lookup_path_from_root("/proc".into()).expect("lookup /proc");
    proc_dir
        .mount(
            WhatToMount::Fs(proc_fs(current_task, FileSystemOptions::default()).expect("proc_fs")),
            MountpointFlags::empty(),
        )
        .expect("mount /proc");

    // Build openat2 directory, symlink, and submount topology.
    root.create_node(current_task, "outside".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
        .expect("mkdir /outside");
    let outside_dir =
        current_task.lookup_path_from_root("/outside".into()).expect("lookup /outside");
    outside_dir
        .create_node(current_task, "secret".into(), mode!(IFREG, 0o644), DeviceId::NONE)
        .expect("create /outside/secret");

    root.create_node(current_task, "sandbox".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
        .expect("mkdir /sandbox");
    let sandbox_dir =
        current_task.lookup_path_from_root("/sandbox".into()).expect("lookup /sandbox");
    sandbox_dir
        .create_node(current_task, "ok".into(), mode!(IFREG, 0o644), DeviceId::NONE)
        .expect("create /sandbox/ok");
    sandbox_dir
        .create_node(current_task, "sub".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
        .expect("mkdir /sandbox/sub");
    sandbox_dir
        .create_symlink(current_task, "abs_escape".into(), "/outside/secret".into())
        .expect("symlink abs_escape");
    sandbox_dir
        .create_symlink(current_task, "abs_root".into(), "/ok".into())
        .expect("symlink abs_root");
    sandbox_dir
        .create_symlink(current_task, "rel_escape".into(), "../outside/secret".into())
        .expect("symlink rel_escape");
    sandbox_dir
        .create_symlink(current_task, "rel_ok".into(), "sub/../ok".into())
        .expect("symlink rel_ok");
    // Also create a node with an empty SymlinkTarget directly at the VFS layer to test defense-in-depth.
    sandbox_dir
        .entry
        .create_entry(current_task, &sandbox_dir.mount, "empty_sym".into(), |dir, _mount, _name| {
            Ok(dir.fs().create_node_and_allocate_node_id(
                starnix_core::vfs::SymlinkNode::new(b"".into(), starnix_uapi::auth::FsCred::root())
                    .0,
                starnix_core::vfs::FsNodeInfo::new(
                    mode!(IFLNK, 0o777),
                    starnix_uapi::auth::FsCred::root(),
                ),
            ))
        })
        .expect("create empty_sym");

    // Submount inside /sandbox/mnt to test RESOLVE_NO_XDEV across trailing symlinks.
    sandbox_dir
        .create_node(current_task, "mnt".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
        .expect("mkdir /sandbox/mnt");
    let mnt_dir =
        current_task.lookup_path_from_root("/sandbox/mnt".into()).expect("lookup /sandbox/mnt");
    let sub_tmpfs = starnix_core::fs::tmpfs::TmpFs::new_fs(current_task.kernel());
    mnt_dir.mount(WhatToMount::Fs(sub_tmpfs), MountpointFlags::empty()).expect("mount sub_tmpfs");
    let mounted_mnt = current_task
        .lookup_path_from_root("/sandbox/mnt".into())
        .expect("lookup mounted /sandbox/mnt");
    mounted_mnt
        .create_node(current_task, "xdev_file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
        .expect("create xdev_file");
    sandbox_dir
        .create_symlink(current_task, "sym_to_xdev".into(), "mnt/xdev_file".into())
        .expect("symlink sym_to_xdev");

    // Also mount procfs inside /sandbox/proc to exercise magic-link (SymlinkTarget::Node) escapes!
    sandbox_dir
        .create_node(current_task, "proc".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
        .expect("mkdir /sandbox/proc");
    let sandbox_proc =
        current_task.lookup_path_from_root("/sandbox/proc".into()).expect("lookup /sandbox/proc");
    sandbox_proc
        .mount(
            WhatToMount::Fs(
                proc_fs(current_task, FileSystemOptions::default()).expect("sandbox proc_fs"),
            ),
            MountpointFlags::empty(),
        )
        .expect("mount /sandbox/proc");

    let sandbox_file = sandbox_dir
        .open(current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY)
        .expect("open sandbox");
    let sandbox_fd = current_task
        .add_file(sandbox_file, starnix_core::vfs::FdFlags::empty())
        .expect("add sandbox_fd");

    // Regular files for record locks & copy_file_range.
    let reg_a_node = root
        .create_node(current_task, "reg_a".into(), mode!(IFREG, 0o644), DeviceId::NONE)
        .expect("create reg_a");
    let reg_b_node = root
        .create_node(current_task, "reg_b".into(), mode!(IFREG, 0o644), DeviceId::NONE)
        .expect("create reg_b");
    let reg_a_file = reg_a_node.open(current_task, OpenFlags::RDWR).expect("open reg_a");
    let reg_b_file = reg_b_node.open(current_task, OpenFlags::RDWR).expect("open reg_b");
    let regular_a_fd =
        current_task.add_file(reg_a_file, starnix_core::vfs::FdFlags::empty()).expect("add reg_a");
    let regular_b_fd =
        current_task.add_file(reg_b_file, starnix_core::vfs::FdFlags::empty()).expect("add reg_b");

    // Seed 64 bytes into reg_a.
    current_task.write_memory(scratch_addr, &[0x41u8; 64]).expect("seed scratch");
    let _ = sys_pwrite64(current_task, regular_a_fd, scratch_addr, 64, 0);

    let _ = SymlinkTarget::Path("".into());
    KernelHarnessState {
        scratch_addr,
        guard_region,
        sandbox_dir,
        sandbox_fd,
        regular_a_fd,
        regular_b_fd,
    }
}

const OPENAT2_PATHS: [&[u8]; 10] = [
    b"abs_escape\0",
    b"abs_root\0",
    b"rel_escape\0",
    b"rel_ok\0",
    b"empty_sym\0",
    b"sym_to_xdev\0",
    b"proc/self/root\0",
    b"proc/self/cwd\0",
    b"../outside/secret\0",
    b"ok\0",
];

const PSEUDO_PATHS: [&str; 6] = [
    "/proc/self/attr/current",
    "/proc/self/attr/exec",
    "/proc/self/attr/fscreate",
    "/proc/self/cmdline",
    "/proc/self/status",
    "/proc/self/maps",
];

fn run_ops(current_task: &mut CurrentTask, state: &KernelHarnessState, input: FuzzVfsInput) {
    for op in input.ops.into_iter().take(12) {
        match op {
            FuzzOp::Openat2 {
                path_choice,
                custom_path,
                resolve_bits,
                use_opath,
                use_nofollow,
                extra_how_bytes,
            } => {
                let mut cpath: Vec<u8> = if path_choice % 11 < 10 {
                    OPENAT2_PATHS[usize::from(path_choice % 11)].to_vec()
                } else {
                    let mut v: Vec<u8> =
                        custom_path.into_iter().filter(|&b| b != 0).take(64).collect();
                    v.push(0);
                    v
                };
                if cpath.len() > 128 {
                    cpath.truncate(127);
                    cpath.push(0);
                }
                current_task.write_memory(state.scratch_addr, &cpath).expect("write path");

                let how_addr = (state.scratch_addr + 256usize).unwrap();
                let valid_resolve_mask = (RESOLVE_BENEATH
                    | RESOLVE_IN_ROOT
                    | RESOLVE_NO_MAGICLINKS
                    | RESOLVE_NO_SYMLINKS
                    | RESOLVE_NO_XDEV
                    | RESOLVE_CACHED) as u64;
                let resolve = if resolve_bits & 1 == 0 {
                    resolve_bits & valid_resolve_mask
                } else {
                    resolve_bits
                };
                let mut flags = O_RDONLY as u64;
                if use_opath {
                    flags |= O_PATH as u64;
                }
                if use_nofollow {
                    flags |= O_NOFOLLOW as u64;
                }
                let how = open_how { flags, mode: 0, resolve };
                current_task.write_memory(how_addr, &[0u8; 64]).expect("zero how");
                current_task.write_object(UserRef::new(how_addr), &how).expect("write open_how");
                let size = std::mem::size_of::<open_how>() + usize::from(extra_how_bytes % 16);

                if let Ok(fd) = sys_openat2(
                    current_task,
                    state.sandbox_fd,
                    UserCString::new(current_task, state.scratch_addr),
                    UserRef::new(how_addr),
                    size,
                ) {
                    if let Ok(opened) = current_task.get_file_allowing_opath(fd) {
                        if (resolve & (RESOLVE_BENEATH as u64 | RESOLVE_IN_ROOT as u64)) != 0 {
                            assert!(
                                opened.name.is_descendant_of(&state.sandbox_dir),
                                "openat2 containment escape! resolve={resolve:#x} opened outside /sandbox"
                            );
                        }
                        if (resolve & (RESOLVE_NO_XDEV as u64)) != 0 {
                            assert_eq!(
                                opened.name.mount, state.sandbox_dir.mount,
                                "openat2 RESOLVE_NO_XDEV crossed mount boundary!"
                            );
                        }
                    }
                    let _ = sys_close(current_task, fd);
                }
            }
            FuzzOp::PseudoFsPread { target_idx, offset, read_len } => {
                let path = PSEUDO_PATHS[usize::from(target_idx) % PSEUDO_PATHS.len()];
                if let Ok(node) = current_task.lookup_path_from_root(path.into()) {
                    if let Ok(file) = node.open(current_task, OpenFlags::RDONLY) {
                        if let Ok(fd) =
                            current_task.add_file(file, starnix_core::vfs::FdFlags::empty())
                        {
                            let len = usize::from(read_len % 4096);
                            let _ = sys_pread64(
                                current_task,
                                fd,
                                state.scratch_addr,
                                len,
                                offset as off_t,
                            );
                            let _ = sys_close(current_task, fd);
                        }
                    }
                }
            }
            FuzzOp::SocketCmsg {
                cmsg_len,
                msg_controllen,
                use_socket_level,
                raw_cmsg_level,
                cmsg_type_choice,
                raw_cmsg_type,
                guard_tail,
                msg_flags,
                payload_len,
            } => {
                let pair_addr = (state.scratch_addr + 512usize).unwrap();
                if sys_socketpair(
                    current_task,
                    AF_UNIX as u32,
                    SOCK_DGRAM | SOCK_NONBLOCK,
                    0,
                    UserRef::new(pair_addr),
                )
                .is_ok()
                {
                    let fds: [FdNumber; 2] =
                        current_task.read_object(UserRef::new(pair_addr)).expect("read socketpair");
                    let page_size = *PAGE_SIZE as usize;
                    let controllen = usize::from(msg_controllen) % 256;
                    let ctrl_addr = if guard_tail && controllen <= page_size {
                        // Place control buffer right against the PROT_NONE guard page!
                        (state.guard_region + (page_size - controllen)).unwrap()
                    } else {
                        (state.scratch_addr + 1024usize).unwrap()
                    };

                    if controllen >= std::mem::size_of::<cmsghdr>() {
                        let cmsg = cmsghdr {
                            cmsg_len: u64::from(cmsg_len),
                            cmsg_level: if use_socket_level {
                                SOL_SOCKET
                            } else {
                                raw_cmsg_level as u32
                            },
                            cmsg_type: match cmsg_type_choice % 3 {
                                0 => SCM_RIGHTS,
                                1 => SCM_CREDENTIALS,
                                _ => raw_cmsg_type as u32,
                            },
                        };
                        let _ = current_task.write_object(UserRef::new(ctrl_addr), &cmsg);
                        // Write valid FD payload inside mapped region if room exists.
                        if controllen >= std::mem::size_of::<cmsghdr>() + 4 {
                            let fd_val: i32 = state.regular_a_fd.raw();
                            let _ = current_task.write_object(
                                UserRef::new((ctrl_addr + std::mem::size_of::<cmsghdr>()).unwrap()),
                                &fd_val,
                            );
                        }
                    }

                    let data_addr = state.scratch_addr;
                    let iov =
                        iovec { iov_base: data_addr.into(), iov_len: u64::from(payload_len % 32) };
                    let iov_addr = (state.scratch_addr + 768usize).unwrap();
                    current_task.write_object(UserRef::new(iov_addr), &iov).expect("write iov");

                    let hdr = msghdr {
                        msg_iov: UserRef::<iovec>::new(iov_addr).into(),
                        msg_iovlen: 1,
                        msg_control: ctrl_addr.into(),
                        msg_controllen: controllen as u64,
                        ..Default::default()
                    };
                    let hdr_addr = (state.scratch_addr + 832usize).unwrap();
                    current_task.write_object(UserRef::new(hdr_addr), &hdr).expect("write msghdr");

                    let send_res = sys_sendmsg(
                        current_task,
                        fds[0],
                        MsgHdrPtr::new(current_task, hdr_addr),
                        msg_flags & 0xffff,
                    );
                    if guard_tail
                        && (cmsg_len as usize) > controllen
                        && controllen >= std::mem::size_of::<cmsghdr>()
                    {
                        // Must NEVER return EFAULT from reading into the unmapped guard page past msg_controllen!
                        if let Err(ref e) = send_res {
                            assert_ne!(
                                e.code,
                                starnix_uapi::errors::EFAULT,
                                "sendmsg read past msg_controllen into guard page! cmsg_len={cmsg_len} controllen={controllen}"
                            );
                        }
                    }

                    let recv_ctrl_addr = (state.scratch_addr + 2048usize).unwrap();
                    let recv_hdr = msghdr {
                        msg_iov: UserRef::<iovec>::new(iov_addr).into(),
                        msg_iovlen: 1,
                        msg_control: recv_ctrl_addr.into(),
                        msg_controllen: 256,
                        ..Default::default()
                    };
                    current_task
                        .write_object(UserRef::new(hdr_addr), &recv_hdr)
                        .expect("write recv msghdr");
                    let _ = sys_recvmsg(
                        current_task,
                        fds[1],
                        MsgHdrPtr::new(current_task, hdr_addr),
                        SOCK_NONBLOCK,
                    );
                    // Close any FDs starting above our permanent fds so SCM_RIGHTS doesn't exhaust FD table.
                    let _ = sys_close(current_task, fds[0]);
                    let _ = sys_close(current_task, fds[1]);
                    for raw in (state.regular_b_fd.raw() + 1)..(state.regular_b_fd.raw() + 16) {
                        let _ = sys_close(current_task, FdNumber::from_raw(raw));
                    }
                }
            }
            FuzzOp::SockOpt { use_netlink, netlink_generic, opt_choice, optval_u32, optlen } => {
                let sock_res = if use_netlink {
                    let proto =
                        if netlink_generic { NETLINK_AUDIT } else { NETLINK_KOBJECT_UEVENT };
                    sys_socket(current_task, AF_NETLINK as u32, SOCK_RAW | SOCK_NONBLOCK, proto)
                } else {
                    sys_socket(current_task, AF_UNIX as u32, SOCK_DGRAM | SOCK_NONBLOCK, 0)
                };
                if let Ok(sock_fd) = sock_res {
                    let optname = match opt_choice % 4 {
                        0 => SO_SNDBUF,
                        1 => SO_RCVBUF,
                        2 => SO_SNDBUFFORCE,
                        _ => SO_RCVBUFFORCE,
                    };
                    current_task
                        .write_object(UserRef::new(state.scratch_addr), &optval_u32)
                        .expect("write optval");
                    let len = u32::from(optlen % 16);
                    let _ = sys_setsockopt(
                        current_task,
                        sock_fd,
                        SOL_SOCKET,
                        optname,
                        state.scratch_addr,
                        len,
                    );
                    let _ = sys_close(current_task, sock_fd);
                }
            }
            FuzzOp::RecordLocksAndCopy {
                l_type_wr,
                l_whence,
                l_start,
                l_len,
                copy_in_off,
                copy_out_off,
                copy_len,
                copy_flags,
            } => {
                let fl = flock {
                    l_type: if l_type_wr { F_WRLCK as i16 } else { F_UNLCK as i16 },
                    l_whence,
                    l_start,
                    l_len,
                    l_pid: 0,
                    ..Default::default()
                };
                current_task
                    .write_object(UserRef::new(state.scratch_addr), &fl)
                    .expect("write flock");
                let _ = sys_fcntl(
                    current_task,
                    state.regular_a_fd,
                    F_SETLK,
                    state.scratch_addr.ptr() as u64,
                );
                let _ = sys_fcntl(
                    current_task,
                    state.regular_a_fd,
                    F_GETLK,
                    state.scratch_addr.ptr() as u64,
                );

                let off_in_ptr = if let Some(off) = copy_in_off {
                    let addr = (state.scratch_addr + 64usize).unwrap();
                    current_task.write_object(UserRef::new(addr), &off).expect("write off_in");
                    OffsetPtr::new(current_task, addr)
                } else {
                    OffsetPtr::null(current_task)
                };
                let off_out_ptr = if let Some(off) = copy_out_off {
                    let addr = (state.scratch_addr + 128usize).unwrap();
                    current_task.write_object(UserRef::new(addr), &off).expect("write off_out");
                    OffsetPtr::new(current_task, addr)
                } else {
                    OffsetPtr::null(current_task)
                };
                let _ = sys_copy_file_range(
                    current_task,
                    state.regular_a_fd,
                    off_in_ptr,
                    state.regular_b_fd,
                    off_out_ptr,
                    usize::from(copy_len % 512),
                    copy_flags,
                );
            }
        }
    }
    let _ = (PROT_READ, PROT_WRITE);
    current_task.trigger_delayed_releaser();
}

#[fuzz]
fn fuzz_vfs_and_sockets(input: FuzzVfsInput) {
    if input.ops.is_empty() {
        return;
    }
    let (done_tx, done_rx) = mpsc::sync_channel(0);
    WORKER.send((input, done_tx)).expect("worker thread panicked during previous input");
    done_rx.recv().expect("worker thread panicked on current input");
}
