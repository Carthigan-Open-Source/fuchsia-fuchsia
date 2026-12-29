// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// TODO(https://github.com/rust-lang/rust/issues/39371): remove
#![allow(non_upper_case_globals)]

use crate::bpf::attachments::{BpfAttachAttr, bpf_prog_attach, bpf_prog_detach};
use crate::bpf::btf::BpfTypeFormat;
use crate::bpf::check_cap_or_sys_admin;
use crate::bpf::fs::{BpfFsDir, BpfHandle, get_bpf_map, get_bpf_object, resolve_pinned_bpf_object};
use crate::bpf::map::{self, BpfMap, BpfMapHandle};
use crate::bpf::program::{Program, VerifierLogLevel, bpf_prog_run};
use crate::mm::{MemoryAccessor, MemoryAccessorExt, PAGE_SIZE};
use crate::security::{self, PermissionFlags};
use crate::task::CurrentTask;
use crate::vfs::socket::{Socket, ZxioBackedSocket};
use crate::vfs::{
    Anon, DirectoryMode, FdFlags, FdNumber, LookupContext, OutputBuffer, UserBuffersOutputBuffer,
};
use ebpf::{EbpfInstruction, MapFlags, MapSchema};
use ebpf_api::btf::{BTF_MAX_SIZE, BtfError, BtfErrorKind, BtfTypes};
use ebpf_api::{MapKey, ProgramType};
use smallvec::smallvec;
use starnix_logging::{log_error, log_trace, log_warn, track_stub};
use starnix_syscalls::{SUCCESS, SyscallResult};
use starnix_types::user_buffer::UserBuffer;
use starnix_uapi::auth::{CAP_BPF, CAP_NET_ADMIN, CAP_SYS_ADMIN};
use starnix_uapi::errors::{EBADF, Errno};
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::{UserAddress, UserCString, UserRef};
use starnix_uapi::{
    BPF_F_PATH_FD, BPF_F_RDONLY, BPF_F_WRONLY, bpf_attr__bindgen_ty_1, bpf_attr__bindgen_ty_2,
    bpf_attr__bindgen_ty_4, bpf_attr__bindgen_ty_5, bpf_attr__bindgen_ty_7, bpf_attr__bindgen_ty_8,
    bpf_attr__bindgen_ty_9, bpf_attr__bindgen_ty_10, bpf_attr__bindgen_ty_12, bpf_btf_info,
    bpf_cmd, bpf_cmd_BPF_BTF_GET_FD_BY_ID, bpf_cmd_BPF_BTF_GET_NEXT_ID, bpf_cmd_BPF_BTF_LOAD,
    bpf_cmd_BPF_ENABLE_STATS, bpf_cmd_BPF_ITER_CREATE, bpf_cmd_BPF_LINK_CREATE,
    bpf_cmd_BPF_LINK_DETACH, bpf_cmd_BPF_LINK_GET_FD_BY_ID, bpf_cmd_BPF_LINK_GET_NEXT_ID,
    bpf_cmd_BPF_LINK_UPDATE, bpf_cmd_BPF_MAP_CREATE, bpf_cmd_BPF_MAP_DELETE_BATCH,
    bpf_cmd_BPF_MAP_DELETE_ELEM, bpf_cmd_BPF_MAP_FREEZE, bpf_cmd_BPF_MAP_GET_FD_BY_ID,
    bpf_cmd_BPF_MAP_GET_NEXT_ID, bpf_cmd_BPF_MAP_GET_NEXT_KEY,
    bpf_cmd_BPF_MAP_LOOKUP_AND_DELETE_BATCH, bpf_cmd_BPF_MAP_LOOKUP_AND_DELETE_ELEM,
    bpf_cmd_BPF_MAP_LOOKUP_BATCH, bpf_cmd_BPF_MAP_LOOKUP_ELEM, bpf_cmd_BPF_MAP_UPDATE_BATCH,
    bpf_cmd_BPF_MAP_UPDATE_ELEM, bpf_cmd_BPF_OBJ_GET, bpf_cmd_BPF_OBJ_GET_INFO_BY_FD,
    bpf_cmd_BPF_OBJ_PIN, bpf_cmd_BPF_PROG_ATTACH, bpf_cmd_BPF_PROG_BIND_MAP,
    bpf_cmd_BPF_PROG_DETACH, bpf_cmd_BPF_PROG_GET_FD_BY_ID, bpf_cmd_BPF_PROG_GET_NEXT_ID,
    bpf_cmd_BPF_PROG_LOAD, bpf_cmd_BPF_PROG_QUERY, bpf_cmd_BPF_PROG_RUN,
    bpf_cmd_BPF_RAW_TRACEPOINT_OPEN, bpf_cmd_BPF_TASK_FD_QUERY, bpf_cmd_BPF_TOKEN_CREATE,
    bpf_map_info, bpf_map_type_BPF_MAP_TYPE_DEVMAP, bpf_map_type_BPF_MAP_TYPE_DEVMAP_HASH,
    bpf_map_type_BPF_MAP_TYPE_RINGBUF, bpf_map_type_BPF_MAP_TYPE_SK_STORAGE, bpf_prog_info, errno,
    error,
};
use zerocopy::{FromBytes, IntoBytes};

/// Maximum accepted BPF verifier/BTF log buffer size (1 GiB - 1), matching Linux 6.4+.
const BPF_LOG_MAX_SIZE: u32 = u32::MAX >> 2;

/// Read the arguments for a BPF command. The ABI works like this: If the arguments struct
/// passed is larger than the kernel knows about, the excess must be zeros. Similarly, if the
/// arguments struct is smaller than the kernel knows about, the kernel fills the excess with
/// zero.
fn read_attr<Attr: FromBytes>(
    current_task: &CurrentTask,
    attr_addr: UserAddress,
    attr_size: u32,
) -> Result<Attr, Errno> {
    let mut attr_size = attr_size as usize;
    let sizeof_attr = std::mem::size_of::<Attr>();

    // Reject oversized `attr_size` or `info_len` values above `PAGE_SIZE` with `E2BIG` to match
    // Linux.
    if attr_size > *PAGE_SIZE as usize {
        return error!(E2BIG);
    }

    // Verify that the extra is all zeros without allocating a user-sized buffer.
    if attr_size > sizeof_attr {
        let mut tail_addr = attr_addr.checked_add(sizeof_attr).ok_or_else(|| errno!(EFAULT))?;
        let mut remaining = attr_size - sizeof_attr;
        let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 512];
        while remaining > 0 {
            let chunk_len = std::cmp::min(remaining, buf.len());
            let bytes = current_task.read_memory(tail_addr, &mut buf[..chunk_len])?;
            if bytes.iter().any(|&byte| byte != 0) {
                return error!(E2BIG);
            }
            tail_addr = tail_addr.checked_add(chunk_len).ok_or_else(|| errno!(EFAULT))?;
            remaining -= chunk_len;
        }

        attr_size = sizeof_attr;
    }

    // If the struct passed is smaller than our definition of the struct, let whatever is not
    // passed be zero.
    current_task.read_object_partial(UserRef::new(attr_addr), attr_size)
}

/// Converts BPF FD access-mode flags (`BPF_F_RDONLY` / `BPF_F_WRONLY`) into `OpenFlags`,
/// rejecting any other bits with `EINVAL`.
fn open_flags_from_bpf_flags(file_flags: u32) -> Result<OpenFlags, Errno> {
    match file_flags {
        BPF_F_RDONLY => Ok(OpenFlags::RDONLY),
        BPF_F_WRONLY => Ok(OpenFlags::WRONLY),
        0 => Ok(OpenFlags::RDWR),
        _ => error!(EINVAL),
    }
}

fn create_bpf_fd(
    current_task: &CurrentTask,
    handle: BpfHandle,
    open_flags: OpenFlags,
) -> Result<SyscallResult, Errno> {
    // All BPF FDs have the CLOEXEC flag turned on by default, and use a private anonymous `FsNode`,
    // so that `FsNode` access checks will not be performed.
    let name = handle.type_name();
    let file = Anon::new_private_file(
        current_task,
        Box::new(handle),
        open_flags | OpenFlags::CLOEXEC,
        name,
    );
    Ok(current_task.add_file(file, FdFlags::CLOEXEC)?.into())
}

fn install_bpf_fd(
    current_task: &CurrentTask,
    obj: impl Into<BpfHandle>,
    open_flags: OpenFlags,
) -> Result<SyscallResult, Errno> {
    let handle: BpfHandle = obj.into();
    handle.security_check_open_fd(current_task, PermissionFlags::from(open_flags))?;
    create_bpf_fd(current_task, handle, open_flags)
}

fn map_btf_error(err: BtfError) -> Errno {
    match err.kind {
        BtfErrorKind::Invalid => errno!(EINVAL, err),
        BtfErrorKind::TooBig => errno!(E2BIG, err),
        BtfErrorKind::Cycle => errno!(EEXIST, err),
    }
}

fn parse_btf_log_level(
    btf_attr: &bpf_attr__bindgen_ty_12,
) -> Result<Option<VerifierLogLevel>, Errno> {
    if btf_attr.btf_log_size > BPF_LOG_MAX_SIZE {
        return error!(EINVAL);
    }
    let has_buf = btf_attr.btf_log_buf != 0;
    let has_size = btf_attr.btf_log_size != 0;
    if has_buf != has_size {
        return error!(EINVAL);
    }
    if btf_attr.btf_log_level == 0 {
        if has_buf {
            return error!(EINVAL);
        }
        return Ok(None);
    }
    let level =
        VerifierLogLevel::from_bits(btf_attr.btf_log_level).ok_or_else(|| errno!(EINVAL))?;
    Ok(Some(level))
}

fn write_btf_log_true_size(
    current_task: &CurrentTask,
    attr_addr: UserAddress,
    attr_size: u32,
    true_size: usize,
) -> Result<(), Errno> {
    let true_size_offset = std::mem::offset_of!(bpf_attr__bindgen_ty_12, btf_log_true_size);
    if attr_size as usize >= true_size_offset + std::mem::size_of::<u32>() {
        let true_size_addr =
            attr_addr.checked_add(true_size_offset).ok_or_else(|| errno!(EFAULT))?;
        let true_size_u32 = u32::try_from(true_size).unwrap_or(u32::MAX);
        current_task.write_object(UserRef::new(true_size_addr), &true_size_u32)?;
    }
    Ok(())
}

fn write_btf_log(
    current_task: &CurrentTask,
    attr_addr: UserAddress,
    attr_size: u32,
    btf_attr: &bpf_attr__bindgen_ty_12,
    level: VerifierLogLevel,
    log: &str,
) -> Result<(), Errno> {
    let log_bytes = log.as_bytes();
    let true_size = log_bytes.len().saturating_add(1);
    let buf_size = btf_attr.btf_log_size as usize;
    let write_result = if buf_size > 0 {
        let truncated = true_size > buf_size;
        let copy_len = buf_size - 1;
        let slice = if !truncated {
            log_bytes
        } else if level.contains(VerifierLogLevel::FIXED) {
            &log_bytes[..copy_len]
        } else {
            &log_bytes[log_bytes.len() - copy_len..]
        };
        let buf_addr = UserAddress::from(btf_attr.btf_log_buf);
        let write_slice =
            if slice.is_empty() { Ok(0) } else { current_task.write_memory(buf_addr, slice) };
        write_slice.and_then(|_| {
            let nul_addr = buf_addr.checked_add(slice.len()).ok_or_else(|| errno!(EFAULT))?;
            current_task.write_memory(nul_addr, b"\0")?;
            if truncated { error!(ENOSPC) } else { Ok(()) }
        })
    } else {
        Ok(())
    };

    write_btf_log_true_size(current_task, attr_addr, attr_size, true_size)?;
    write_result
}

fn get_bpf_btf_info(
    current_task: &CurrentTask,
    get_info_attr: &bpf_attr__bindgen_ty_9,
    btf: &BpfTypeFormat,
) -> Result<Vec<u8>, Errno> {
    let user_info: bpf_btf_info =
        read_attr(current_task, UserAddress::from(get_info_attr.info), get_info_attr.info_len)?;
    if (user_info.name == 0) != (user_info.name_len == 0) {
        return error!(EINVAL);
    }
    let raw = btf.raw_data();
    if user_info.btf_size > 0 {
        if user_info.btf == 0 {
            return error!(EFAULT);
        }
        let copy_len = std::cmp::min(raw.len(), user_info.btf_size as usize);
        current_task.write_memory(UserAddress::from(user_info.btf), &raw[..copy_len])?;
    }
    if user_info.name_len > 0 {
        current_task.write_memory(UserAddress::from(user_info.name), b"\0")?;
    }
    Ok(bpf_btf_info {
        btf: user_info.btf,
        btf_size: raw.len() as u32,
        id: btf.id(),
        name: user_info.name,
        name_len: 0,
        kernel_btf: 0,
    }
    .as_bytes()
    .to_owned())
}

fn read_map_key(
    current_task: &CurrentTask,
    addr: UserAddress,
    map: &BpfMapHandle,
) -> Result<MapKey, Errno> {
    let key_size = map.schema().key_size as usize;
    let mut key = current_task.read_objects_to_smallvec(UserRef::<u8>::new(addr), key_size)?;

    // With sk_storage maps the key is interpreted as a socket file descriptor.
    if map.schema().map_type == bpf_map_type_BPF_MAP_TYPE_SK_STORAGE {
        let fd = FdNumber::from_raw(
            i32::read_from_bytes(&key[..]).expect("invalid key size in sk_storage map"),
        );
        let file = current_task.files().get(fd)?;
        let socket = Socket::get_from_file(&file)?;
        let socket = socket.downcast_socket::<ZxioBackedSocket>().ok_or_else(|| errno!(EINVAL))?;
        let cookie = socket.get_socket_cookie()?;
        key = MapKey::from_slice(cookie.as_bytes());
    }

    Ok(key)
}

fn validate_bpf_name(name: &[u8]) -> Result<&str, Errno> {
    let name = std::ffi::CStr::from_bytes_until_nul(name)
        .map_err(|_| errno!(EINVAL))?
        .to_str()
        .map_err(|_| errno!(EINVAL))?;
    // Only alphanumeric characters, '_' and '.' are allowed in map names (see
    // https://docs.kernel.org/bpf/maps.html).
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.') {
        return error!(EINVAL);
    }
    Ok(name)
}

fn get_bpf_prog_info(
    current_task: &CurrentTask,
    get_info_attr: &bpf_attr__bindgen_ty_9,
    type_: u32,
    prog: Option<&Program>,
) -> Result<Vec<u8>, Errno> {
    let user_info: bpf_prog_info =
        read_attr(current_task, UserAddress::from(get_info_attr.info), get_info_attr.info_len)?;
    // Only report `jited_prog_len` and `xlated_prog_len` (and copy instructions) when the caller
    // has `CAP_BPF` or `CAP_SYS_ADMIN`, matching Linux `BPF_OBJ_GET_INFO_BY_FD`.
    let bpf_capable = check_cap_or_sys_admin(current_task, CAP_BPF).is_ok();
    let (id, jited_prog_len, xlated_prog_len) = match prog {
        Some(prog) => (
            prog.id(),
            if bpf_capable { prog.jited_prog_len() } else { 0 },
            if bpf_capable { prog.xlated_prog_len() } else { 0 },
        ),
        // Stubbed programs have no verified bytecode; report a non-zero length when JIT is
        // supported and the caller is privileged so loaders such as `NetBpfLoad` accept them.
        None => (0, u32::from(bpf_capable && ebpf::jit::IS_SUPPORTED), 0),
    };
    if jited_prog_len > 0 && user_info.jited_prog_len > 0 {
        if user_info.jited_prog_insns == 0 {
            return error!(EFAULT);
        }
        // Leave `jited_prog_insns` set to `0` (matching Linux when raw JIT image dumping is
        // unavailable) so two-pass callers that allocate buffers for all non-zero lengths still
        // succeed.
        track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_OBJ_GET_INFO_BY_FD jited_prog_insns");
    }
    let mut xlated_prog_insns = 0;
    if let Some(prog) = prog
        && xlated_prog_len > 0
        && user_info.xlated_prog_len > 0
    {
        if user_info.xlated_prog_insns == 0 {
            return error!(EFAULT);
        }
        let copy_len = std::cmp::min(xlated_prog_len as usize, user_info.xlated_prog_len as usize);
        let insn_bytes = prog.xlated_prog_bytes(copy_len);
        current_task.write_memory(UserAddress::from(user_info.xlated_prog_insns), &insn_bytes)?;
        xlated_prog_insns = user_info.xlated_prog_insns;
    }
    Ok(bpf_prog_info {
        type_,
        id,
        jited_prog_len,
        xlated_prog_len,
        xlated_prog_insns,
        ..Default::default()
    }
    .as_bytes()
    .to_owned())
}

pub fn sys_bpf(
    current_task: &CurrentTask,
    cmd: bpf_cmd,
    attr_addr: UserAddress,
    attr_size: u32,
) -> Result<SyscallResult, Errno> {
    // The best available documentation on the various BPF commands is at
    // https://www.kernel.org/doc/html/latest/userspace-api/ebpf/syscall.html.
    // Comments on commands are copied from there.
    if (attr_size as usize) > *PAGE_SIZE as usize {
        return error!(E2BIG);
    }

    match cmd {
        // Create a map and return a file descriptor that refers to the map.
        bpf_cmd_BPF_MAP_CREATE => {
            let map_attr: bpf_attr__bindgen_ty_1 = read_attr(current_task, attr_addr, attr_size)?;
            log_trace!("BPF_MAP_CREATE {:?}", map_attr);
            security::check_bpf_access(current_task, cmd, &map_attr, attr_size)?;

            let map_type = map_attr.map_type;
            let raw_flags =
                MapFlags::from_bits(map_attr.map_flags).ok_or_else(|| errno!(EINVAL))?;
            let open_flags = open_flags_from_bpf_flags(
                (raw_flags & (MapFlags::SyscallReadOnly | MapFlags::SyscallWriteOnly)).bits(),
            )?;
            if open_flags != OpenFlags::RDWR
                && (map_type == bpf_map_type_BPF_MAP_TYPE_RINGBUF
                    || map_type == bpf_map_type_BPF_MAP_TYPE_SK_STORAGE)
            {
                return error!(EINVAL);
            }
            let mut flags =
                raw_flags.difference(MapFlags::SyscallReadOnly | MapFlags::SyscallWriteOnly);
            // To quote
            // https://cs.android.com/android/platform/superproject/+/master:system/bpf/libbpf_android/Loader.cpp;l=670;drc=28e295395471b33e662b7116378d15f1e88f0864
            // "DEVMAPs are readonly from the bpf program side's point of view, as such the kernel
            // in kernel/bpf/devmap.c dev_map_init_map() will set the flag"
            if map_type == bpf_map_type_BPF_MAP_TYPE_DEVMAP
                || map_type == bpf_map_type_BPF_MAP_TYPE_DEVMAP_HASH
            {
                flags |= MapFlags::ProgReadOnly;
            }

            let schema = MapSchema {
                map_type,
                key_size: map_attr.key_size,
                value_size: map_attr.value_size,
                max_entries: map_attr.max_entries,
                flags,
            };

            let name = validate_bpf_name(map_attr.map_name.as_bytes())?;
            let map =
                BpfMap::new(current_task, schema, name, security::bpf_map_alloc(current_task))?;
            install_bpf_fd(current_task, map, open_flags)
        }

        bpf_cmd_BPF_MAP_LOOKUP_ELEM => {
            let elem_attr: bpf_attr__bindgen_ty_2 = read_attr(current_task, attr_addr, attr_size)?;
            log_trace!("BPF_MAP_LOOKUP_ELEM");
            security::check_bpf_access(current_task, cmd, &elem_attr, attr_size)?;
            let map_fd = FdNumber::from_raw(elem_attr.map_fd as i32);
            let map = get_bpf_map(current_task, map_fd, PermissionFlags::READ)?;

            let key = read_map_key(current_task, UserAddress::from(elem_attr.key), &map)?;

            // SAFETY: this union object was created with FromBytes so it's safe to access any
            // variant because all variants must be valid with all bit patterns.
            let user_value = UserAddress::from(unsafe { elem_attr.__bindgen_anon_1.value });

            let value = {
                let suspend_lock =
                    current_task.kernel().suspend_resume_manager.acquire_ebpf_suspend_lock();
                map.locked(&suspend_lock).load(&key).ok_or_else(|| errno!(ENOENT))?
            };
            current_task.write_memory(user_value, &value)?;

            Ok(SUCCESS)
        }

        // Create or update an element (key/value pair) in a specified map.
        bpf_cmd_BPF_MAP_UPDATE_ELEM => {
            let elem_attr: bpf_attr__bindgen_ty_2 = read_attr(current_task, attr_addr, attr_size)?;
            log_trace!("BPF_MAP_UPDATE_ELEM");
            security::check_bpf_access(current_task, cmd, &elem_attr, attr_size)?;
            let map_fd = FdNumber::from_raw(elem_attr.map_fd as i32);
            let map = get_bpf_map(current_task, map_fd, PermissionFlags::WRITE)?;

            // Get the frozen state and keep the lock to prevent a race.
            let frozen = map.frozen();

            if *frozen {
                return error!(EPERM);
            }

            let flags = elem_attr.flags;
            let key = read_map_key(current_task, UserAddress::from(elem_attr.key), &map)?;

            // SAFETY: this union object was created with FromBytes so it's safe to access any
            // variant because all variants must be valid with all bit patterns.
            let user_value = UserAddress::from(unsafe { elem_attr.__bindgen_anon_1.value });
            let mut value =
                current_task.read_memory_to_vec(user_value, map.schema().value_size as usize)?;

            let suspend_lock =
                current_task.kernel().suspend_resume_manager.acquire_ebpf_suspend_lock();

            map.locked(&suspend_lock)
                .update(&key[..], value.as_mut_bytes().into(), flags)
                .map_err(map::map_error_to_errno)?;
            Ok(SUCCESS)
        }

        bpf_cmd_BPF_MAP_DELETE_ELEM => {
            let elem_attr: bpf_attr__bindgen_ty_2 = read_attr(current_task, attr_addr, attr_size)?;
            log_trace!("BPF_MAP_DELETE_ELEM");
            security::check_bpf_access(current_task, cmd, &elem_attr, attr_size)?;
            let map_fd = FdNumber::from_raw(elem_attr.map_fd as i32);
            let map = get_bpf_map(current_task, map_fd, PermissionFlags::WRITE)?;

            // Get the frozen state and keep the lock to prevent a race.
            let frozen = map.frozen();

            if *frozen {
                return error!(EPERM);
            }

            let key = read_map_key(current_task, UserAddress::from(elem_attr.key), &map)?;

            let suspend_lock =
                current_task.kernel().suspend_resume_manager.acquire_ebpf_suspend_lock();

            map.locked(&suspend_lock).delete(&key).map_err(map::map_error_to_errno)?;
            Ok(SUCCESS)
        }

        // Look up an element by key in a specified map and return the key of the next element. Can
        // be used to iterate over all elements in the map.
        bpf_cmd_BPF_MAP_GET_NEXT_KEY => {
            let elem_attr: bpf_attr__bindgen_ty_2 = read_attr(current_task, attr_addr, attr_size)?;
            log_trace!("BPF_MAP_GET_NEXT_KEY");
            security::check_bpf_access(current_task, cmd, &elem_attr, attr_size)?;
            let map_fd = FdNumber::from_raw(elem_attr.map_fd as i32);
            let map = get_bpf_map(current_task, map_fd, PermissionFlags::READ)?;

            let key = if elem_attr.key != 0 {
                Some(read_map_key(current_task, UserAddress::from(elem_attr.key), &map)?)
            } else {
                None
            };

            let next_key = {
                let suspend_lock =
                    current_task.kernel().suspend_resume_manager.acquire_ebpf_suspend_lock();
                map.locked(&suspend_lock)
                    .get_next_key(key.as_ref().map(|k| &k[..]))
                    .map_err(map::map_error_to_errno)?
            };

            // SAFETY: this union object was created with FromBytes so it's safe to access any
            // variant (right?)
            let user_next_key = UserAddress::from(unsafe { elem_attr.__bindgen_anon_1.next_key });
            current_task.write_memory(user_next_key, &next_key)?;

            Ok(SUCCESS)
        }

        // Verify and load an eBPF program, returning a new file descriptor associated with the
        // program.
        bpf_cmd_BPF_PROG_LOAD => {
            let prog_attr: bpf_attr__bindgen_ty_4 = read_attr(current_task, attr_addr, attr_size)?;
            log_trace!("BPF_PROG_LOAD");
            security::check_bpf_access(current_task, cmd, &prog_attr, attr_size)?;

            let info = Program::check_load_access(current_task, &prog_attr)?;

            let user_code = UserRef::<u64>::new(UserAddress::from(prog_attr.insns));
            let code = current_task
                .read_objects_to_vec(user_code, prog_attr.insn_cnt as usize)?
                .into_iter()
                .map(EbpfInstruction::from)
                .collect::<Vec<_>>();

            let mut log_buffer =
                if prog_attr.log_level != 0 && prog_attr.log_buf != 0 && prog_attr.log_size > 1 {
                    UserBuffersOutputBuffer::unified_new(
                        current_task,
                        smallvec![UserBuffer {
                            address: prog_attr.log_buf.into(),
                            length: prog_attr.log_size as usize,
                        }],
                    )?
                } else {
                    UserBuffersOutputBuffer::unified_new(current_task, smallvec![])?
                };
            let name = validate_bpf_name(prog_attr.prog_name.as_bytes())?;
            let program_type = info.program_type;
            let program = Program::new(current_task, info, &mut log_buffer, code);
            if log_buffer.available() > 0 && log_buffer.bytes_written() == 0 {
                log_buffer.write_all(b"\0")?;
            }
            let program_or_stub = match (program, program_type) {
                (Ok(program), _) => BpfHandle::Program(program),

                // Create a stub only if it's allowed for the `program_type`
                // and bpf_v2 is not enabled.
                (Err(e), ProgramType::SockOps | ProgramType::Kprobe)
                    if !current_task.kernel().features.bpf_v2 =>
                {
                    log_warn!(
                        "Creating a stub for eBPF program {name}, type={program_type:?}: {e:?}"
                    );
                    BpfHandle::ProgramStub(prog_attr.prog_type)
                }

                (Err(e), _) => {
                    log_error!("Unable to load eBPF program {name}, type={program_type:?}: {e:?}");
                    return Err(e.into());
                }
            };
            install_bpf_fd(current_task, program_or_stub, OpenFlags::RDWR)
        }

        // Attach an eBPF program to a target_fd at the specified attach_type hook.
        bpf_cmd_BPF_PROG_ATTACH => {
            let attach_attr: BpfAttachAttr = read_attr(current_task, attr_addr, attr_size)?;
            security::check_bpf_access(current_task, cmd, &attach_attr, attr_size)?;
            bpf_prog_attach(current_task, attach_attr)
        }

        // Obtain information about eBPF programs associated with the specified attach_type hook.
        bpf_cmd_BPF_PROG_QUERY => {
            let mut prog_attr: bpf_attr__bindgen_ty_10 =
                read_attr(current_task, attr_addr, attr_size)?;
            log_trace!("BPF_PROG_QUERY");
            security::check_bpf_access(current_task, cmd, &prog_attr, attr_size)?;
            security::check_task_capable(current_task, CAP_NET_ADMIN)?;

            // SAFETY: reading target_fd from a union is always safe.
            let target_fd = unsafe { prog_attr.__bindgen_anon_1.target_fd };
            let target_fd = FdNumber::from_raw(target_fd as i32);
            let attach_type = ebpf_api::AttachType::from(prog_attr.attach_type);

            let ids = current_task.kernel().ebpf_state.attachments.query_prog(
                current_task,
                target_fd,
                attach_type,
            )?;

            let count = ids.len() as u32;
            let mut res = Ok(SUCCESS);

            // Limit to caller's provided buffer size. When `prog_cnt == 0` or `prog_ids == 0`,
            // only the total program count is written to `prog_cnt` without returning `ENOSPC`.
            // SAFETY: reading prog_cnt from a union is always safe.
            let user_prog_cnt = unsafe { prog_attr.__bindgen_anon_2.prog_cnt };
            if user_prog_cnt != 0 && prog_attr.prog_ids != 0 {
                let to_copy = std::cmp::min(user_prog_cnt, count) as usize;
                if to_copy > 0 {
                    current_task.write_memory(
                        UserAddress::from(prog_attr.prog_ids),
                        ids[..to_copy].as_bytes(),
                    )?;
                }
                if user_prog_cnt < count {
                    res = error!(ENOSPC);
                }
            }

            prog_attr.__bindgen_anon_2.prog_cnt = count;
            prog_attr.attach_flags = 0;
            current_task.write_memory(attr_addr, prog_attr.as_bytes())?;
            res
        }

        // Pin an eBPF program or map referred by the specified bpf_fd to the provided pathname on
        // the filesystem.
        bpf_cmd_BPF_OBJ_PIN => {
            let pin_attr: bpf_attr__bindgen_ty_5 = read_attr(current_task, attr_addr, attr_size)?;
            log_trace!("BPF_OBJ_PIN {:?}", pin_attr);
            security::check_bpf_access(current_task, cmd, &pin_attr, attr_size)?;
            if pin_attr.file_flags == BPF_F_PATH_FD {
                track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_OBJ_PIN BPF_F_PATH_FD");
            }
            if pin_attr.file_flags != 0 || pin_attr.path_fd != 0 {
                return error!(EINVAL);
            }
            let bpf_fd = FdNumber::from_raw(pin_attr.bpf_fd as i32);
            // Linux reports `EINVAL` for invalid, closed, `O_PATH`, and non-BPF descriptors in
            // `BPF_OBJ_PIN`, and only pins map and program descriptors.
            let object = get_bpf_object(current_task, bpf_fd)
                .map_err(|e| if e == EBADF { errno!(EINVAL) } else { e })?;
            if !matches!(
                object,
                BpfHandle::Map(_) | BpfHandle::Program(_) | BpfHandle::ProgramStub(_)
            ) {
                return error!(EINVAL);
            }
            let path_addr = UserCString::new(UserAddress::from(pin_attr.pathname));
            let pathname = current_task.read_path(path_addr)?;
            if pathname.is_empty() {
                return error!(ENOENT);
            }
            let mut context = LookupContext::default();
            let (parent, basename) = current_task.lookup_parent_at(
                &mut context,
                FdNumber::AT_FDCWD,
                pathname.as_ref(),
            )?;
            if !parent.entry.node.is_dir() {
                return error!(ENOTDIR);
            }
            if context.directory_mode == DirectoryMode::MustBeDirectory {
                return error!(ENOENT);
            }
            let bpf_dir =
                parent.entry.node.downcast_ops::<BpfFsDir>().ok_or_else(|| errno!(EINVAL))?;
            bpf_dir.register_pin(current_task, &parent, basename, object)?;
            Ok(SUCCESS)
        }

        // Open a file descriptor for the eBPF object pinned to the specified pathname.
        bpf_cmd_BPF_OBJ_GET => {
            let path_attr: bpf_attr__bindgen_ty_5 = read_attr(current_task, attr_addr, attr_size)?;
            log_trace!("BPF_OBJ_GET {:?}", path_attr);
            security::check_bpf_access(current_task, cmd, &path_attr, attr_size)?;
            let path_addr = UserCString::new(UserAddress::from(path_attr.pathname));
            let open_flags = open_flags_from_bpf_flags(path_attr.file_flags)?;
            let pathname = current_task.read_path(path_addr)?;
            let handle = resolve_pinned_bpf_object(current_task, pathname.as_ref(), open_flags)?;
            create_bpf_fd(current_task, handle, open_flags)
        }

        // Obtain information about the eBPF object corresponding to bpf_fd.
        bpf_cmd_BPF_OBJ_GET_INFO_BY_FD => {
            let mut get_info_attr: bpf_attr__bindgen_ty_9 =
                read_attr(current_task, attr_addr, attr_size)?;
            log_trace!("BPF_OBJ_GET_INFO_BY_FD {:?}", get_info_attr);
            security::check_bpf_access(current_task, cmd, &get_info_attr, attr_size)?;
            let bpf_fd = FdNumber::from_raw(get_info_attr.bpf_fd as i32);
            // Linux returns `EBADFD` (rather than `EBADF`) for invalid, closed, or `O_PATH`
            // descriptors here.
            let object = get_bpf_object(current_task, bpf_fd)
                .map_err(|e| if e == EBADF { errno!(EBADFD) } else { e })?;

            let mut info = match object {
                BpfHandle::Map(map) => {
                    let schema = map.schema();
                    bpf_map_info {
                        type_: schema.map_type,
                        id: map.id(),
                        key_size: schema.key_size,
                        value_size: schema.value_size,
                        max_entries: schema.max_entries,
                        map_flags: schema.flags.bits(),
                        ..Default::default()
                    }
                    .as_bytes()
                    .to_owned()
                }
                BpfHandle::Program(prog) => get_bpf_prog_info(
                    current_task,
                    &get_info_attr,
                    prog.info.program_type.into(),
                    Some(&prog),
                )?,
                BpfHandle::ProgramStub(type_) => {
                    get_bpf_prog_info(current_task, &get_info_attr, type_, None)?
                }
                BpfHandle::BpfTypeFormat(btf) => {
                    get_bpf_btf_info(current_task, &get_info_attr, &btf)?
                }
            };

            // If info_len is larger than info, write out the full length of info and write the
            // smaller size into info_len. If info_len is smaller, truncate info.
            // TODO(tbodt): This is just a guess for the behavior. Works with BpfSyscallWrappers.h,
            // but could be wrong.
            info.truncate(get_info_attr.info_len as usize);
            get_info_attr.info_len = info.len() as u32;
            current_task.write_memory(UserAddress::from(get_info_attr.info), &info)?;
            current_task.write_memory(attr_addr, get_info_attr.as_bytes())?;
            Ok(SUCCESS)
        }

        // Verify and load BPF Type Format (BTF) metadata into the kernel, returning a new file
        // descriptor associated with the metadata. BTF is described in more detail at
        // https://www.kernel.org/doc/html/latest/bpf/btf.html.
        bpf_cmd_BPF_BTF_LOAD => {
            let btf_attr: bpf_attr__bindgen_ty_12 = read_attr(current_task, attr_addr, attr_size)?;
            log_trace!("BPF_BTF_LOAD {:?}", btf_attr);
            security::check_bpf_access(current_task, cmd, &btf_attr, attr_size)?;
            if btf_attr.btf_flags != 0 || btf_attr.btf_token_fd != 0 {
                return error!(EINVAL);
            }
            check_cap_or_sys_admin(current_task, CAP_BPF)?;
            if btf_attr.btf_size as usize > BTF_MAX_SIZE {
                return error!(E2BIG);
            }
            let log_level = parse_btf_log_level(&btf_attr)?;
            let data = match current_task
                .read_memory_to_vec(UserAddress::from(btf_attr.btf), btf_attr.btf_size as usize)
            {
                Ok(data) => data,
                Err(err) => {
                    write_btf_log_true_size(current_task, attr_addr, attr_size, 0)?;
                    return Err(err);
                }
            };
            let (parse_result, log) = BtfTypes::parse_with_log(data, log_level.is_some());
            if let Some(level) = log_level {
                write_btf_log(current_task, attr_addr, attr_size, &btf_attr, level, &log)?;
            } else {
                write_btf_log_true_size(current_task, attr_addr, attr_size, 0)?;
            }
            let btf = parse_result.map_err(map_btf_error)?;
            let handle = BpfTypeFormat::new(current_task, btf)?;
            install_bpf_fd(current_task, handle, OpenFlags::RDONLY)
        }
        bpf_cmd_BPF_PROG_DETACH => {
            let attach_attr: BpfAttachAttr = read_attr(current_task, attr_addr, attr_size)?;
            security::check_bpf_access(current_task, cmd, &attach_attr, attr_size)?;
            // Linux gates cgroup BPF_PROG_DETACH on the BPF LSM hook rather than CAP_NET_ADMIN.
            bpf_prog_detach(current_task, attach_attr)
        }
        bpf_cmd_BPF_PROG_RUN => {
            let mut run_attr: bpf_attr__bindgen_ty_7 =
                read_attr(current_task, attr_addr, attr_size)?;
            log_trace!("BPF_PROG_RUN {:?}", run_attr);
            security::check_bpf_access(current_task, cmd, &run_attr, attr_size)?;
            // Capabilities are enforced when loading programs, not in BPF_PROG_RUN, matching Linux.
            let bpf_fd = FdNumber::from_raw(run_attr.prog_fd as i32);
            let object = get_bpf_object(current_task, bpf_fd)?;
            let program = object.as_program()?;
            security::check_bpf_prog_access(current_task, &program.security_state)?;
            bpf_prog_run(current_task, program, &mut run_attr, attr_addr, attr_size)
        }
        bpf_cmd_BPF_PROG_GET_NEXT_ID => {
            security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
            let mut get_next_attr: bpf_attr__bindgen_ty_8 =
                read_attr(current_task, attr_addr, attr_size)?;
            // SAFETY: Reading u32 value from a union is safe.
            let start_id = unsafe { get_next_attr.__bindgen_anon_1.start_id };
            get_next_attr.next_id = current_task
                .kernel()
                .ebpf_state
                .get_next_program_id(start_id)
                .ok_or_else(|| errno!(ENOENT))?;
            current_task.write_object(UserRef::new(attr_addr), &get_next_attr)?;
            Ok(SUCCESS)
        }
        bpf_cmd_BPF_MAP_GET_NEXT_ID => {
            security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
            let mut get_next_attr: bpf_attr__bindgen_ty_8 =
                read_attr(current_task, attr_addr, attr_size)?;
            // SAFETY: Reading u32 value from a union is safe.
            let start_id = unsafe { get_next_attr.__bindgen_anon_1.start_id };
            get_next_attr.next_id = current_task
                .kernel()
                .ebpf_state
                .get_next_map_id(start_id)
                .ok_or_else(|| errno!(ENOENT))?;
            current_task.write_object(UserRef::new(attr_addr), &get_next_attr)?;
            Ok(SUCCESS)
        }
        bpf_cmd_BPF_PROG_GET_FD_BY_ID => {
            security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
            let get_by_id_attr: bpf_attr__bindgen_ty_8 =
                read_attr(current_task, attr_addr, attr_size)?;
            // SAFETY: Reading u32 value from a union is safe.
            let prog_id = unsafe { get_by_id_attr.__bindgen_anon_1.prog_id };
            let prog = current_task
                .kernel()
                .ebpf_state
                .get_program_by_id(prog_id)
                .ok_or_else(|| errno!(ENOENT))?;
            install_bpf_fd(current_task, prog, OpenFlags::RDWR)
        }
        bpf_cmd_BPF_MAP_GET_FD_BY_ID => {
            security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
            let get_by_id_attr: bpf_attr__bindgen_ty_8 =
                read_attr(current_task, attr_addr, attr_size)?;
            security::check_bpf_access(current_task, cmd, &get_by_id_attr, attr_size)?;
            let open_flags = open_flags_from_bpf_flags(get_by_id_attr.open_flags)?;
            // SAFETY: Reading u32 value from a union is safe.
            let map_id = unsafe { get_by_id_attr.__bindgen_anon_1.map_id };
            let map = current_task
                .kernel()
                .ebpf_state
                .get_map_by_id(map_id)
                .ok_or_else(|| errno!(ENOENT))?;
            install_bpf_fd(current_task, map, open_flags)
        }
        bpf_cmd_BPF_RAW_TRACEPOINT_OPEN => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_RAW_TRACEPOINT_OPEN");
            error!(EINVAL)
        }
        bpf_cmd_BPF_BTF_GET_FD_BY_ID => {
            let get_by_id_attr: bpf_attr__bindgen_ty_8 =
                read_attr(current_task, attr_addr, attr_size)?;
            security::check_bpf_access(current_task, cmd, &get_by_id_attr, attr_size)?;
            if get_by_id_attr.next_id != 0 || get_by_id_attr.open_flags != 0 {
                return error!(EINVAL);
            }
            security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
            // SAFETY: Reading u32 value from a union is safe.
            let btf_id = unsafe { get_by_id_attr.__bindgen_anon_1.btf_id };
            let btf = current_task
                .kernel()
                .ebpf_state
                .get_btf_by_id(btf_id)
                .ok_or_else(|| errno!(ENOENT))?;
            install_bpf_fd(current_task, btf, OpenFlags::RDONLY)
        }
        bpf_cmd_BPF_TASK_FD_QUERY => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_TASK_FD_QUERY");
            error!(EINVAL)
        }
        bpf_cmd_BPF_MAP_LOOKUP_AND_DELETE_ELEM => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_MAP_LOOKUP_AND_DELETE_ELEM");
            error!(EINVAL)
        }
        bpf_cmd_BPF_MAP_FREEZE => {
            let elem_attr: bpf_attr__bindgen_ty_2 = read_attr(current_task, attr_addr, attr_size)?;
            log_trace!("BPF_MAP_FREEZE");
            security::check_bpf_access(current_task, cmd, &elem_attr, attr_size)?;
            let map_fd = FdNumber::from_raw(elem_attr.map_fd as i32);
            let map = get_bpf_map(current_task, map_fd, PermissionFlags::WRITE)?;
            map.freeze()?;
            Ok(SUCCESS)
        }
        bpf_cmd_BPF_BTF_GET_NEXT_ID => {
            let get_next_attr: bpf_attr__bindgen_ty_8 =
                read_attr(current_task, attr_addr, attr_size)?;
            security::check_bpf_access(current_task, cmd, &get_next_attr, attr_size)?;
            if get_next_attr.open_flags != 0 {
                return error!(EINVAL);
            }
            // SAFETY: Reading u32 value from a union is safe.
            let start_id = unsafe { get_next_attr.__bindgen_anon_1.start_id };
            if start_id >= i32::MAX as u32 {
                return error!(EINVAL);
            }
            security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
            let next_id = current_task
                .kernel()
                .ebpf_state
                .get_next_btf_id(start_id)
                .ok_or_else(|| errno!(ENOENT))?;
            let next_id_addr = attr_addr
                .checked_add(std::mem::offset_of!(bpf_attr__bindgen_ty_8, next_id))
                .ok_or_else(|| errno!(EFAULT))?;
            current_task.write_object(UserRef::new(next_id_addr), &next_id)?;
            Ok(SUCCESS)
        }
        bpf_cmd_BPF_MAP_LOOKUP_BATCH => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_MAP_LOOKUP_BATCH");
            error!(EINVAL)
        }
        bpf_cmd_BPF_MAP_LOOKUP_AND_DELETE_BATCH => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_MAP_LOOKUP_AND_DELETE_BATCH");
            error!(EINVAL)
        }
        bpf_cmd_BPF_MAP_UPDATE_BATCH => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_MAP_UPDATE_BATCH");
            error!(EINVAL)
        }
        bpf_cmd_BPF_MAP_DELETE_BATCH => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_MAP_DELETE_BATCH");
            error!(EINVAL)
        }
        bpf_cmd_BPF_LINK_CREATE => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_LINK_CREATE");
            error!(EINVAL)
        }
        bpf_cmd_BPF_LINK_UPDATE => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_LINK_UPDATE");
            error!(EINVAL)
        }
        bpf_cmd_BPF_LINK_GET_FD_BY_ID => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_LINK_GET_FD_BY_ID");
            error!(EINVAL)
        }
        bpf_cmd_BPF_LINK_GET_NEXT_ID => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_LINK_GET_NEXT_ID");
            error!(EINVAL)
        }
        bpf_cmd_BPF_ENABLE_STATS => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_ENABLE_STATS");
            error!(EINVAL)
        }
        bpf_cmd_BPF_ITER_CREATE => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_ITER_CREATE");
            error!(EINVAL)
        }
        bpf_cmd_BPF_LINK_DETACH => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_LINK_DETACH");
            error!(EINVAL)
        }
        bpf_cmd_BPF_PROG_BIND_MAP => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_PROG_BIND_MAP");
            error!(EINVAL)
        }
        bpf_cmd_BPF_TOKEN_CREATE => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "BPF_TOKEN_CREATE");
            error!(EINVAL)
        }
        _ => {
            track_stub!(TODO("https://fxbug.dev/322874055"), "bpf", cmd);
            error!(EINVAL)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::KernelFeatures;
    use crate::testing::{map_memory_anywhere, spawn_kernel_with_features_and_run};
    use ebpf::{
        BPF_ALU64, BPF_CALL, BPF_DW, BPF_EXIT, BPF_JMP, BPF_K, BPF_LDX, BPF_MEM, BPF_MOV, BPF_W,
    };
    use starnix_uapi::{
        __sk_buff, bpf_prog_type_BPF_PROG_TYPE_KPROBE, bpf_prog_type_BPF_PROG_TYPE_SCHED_CLS,
        bpf_prog_type_BPF_PROG_TYPE_SOCK_OPS, bpf_sock,
    };
    use std::mem::offset_of;
    use zerocopy::Immutable;

    #[repr(C)]
    #[derive(IntoBytes, Immutable)]
    struct ProgLoadAttrPrefix {
        prog_type: u32,
        insn_cnt: u32,
        insns: u64,
        license: u64,
    }

    fn load_program_via_syscall(
        current_task: &CurrentTask,
        prog_type: u32,
        code: &[EbpfInstruction],
    ) -> Result<FdNumber, Errno> {
        const {
            assert!(
                offset_of!(bpf_attr__bindgen_ty_4, prog_type)
                    == offset_of!(ProgLoadAttrPrefix, prog_type)
            );
            assert!(
                offset_of!(bpf_attr__bindgen_ty_4, insn_cnt)
                    == offset_of!(ProgLoadAttrPrefix, insn_cnt)
            );
            assert!(
                offset_of!(bpf_attr__bindgen_ty_4, insns) == offset_of!(ProgLoadAttrPrefix, insns)
            );
            assert!(
                offset_of!(bpf_attr__bindgen_ty_4, license)
                    == offset_of!(ProgLoadAttrPrefix, license)
            );
            assert!(size_of::<ProgLoadAttrPrefix>().is_multiple_of(align_of::<u64>()));
        }

        let raw_insns: Vec<u64> = code.iter().copied().map(u64::from).collect();
        let insns_size = raw_insns.len() * size_of::<u64>();
        let license = b"GPL\0";
        let total_size = size_of::<ProgLoadAttrPrefix>() + insns_size + license.len();
        assert!(total_size <= *PAGE_SIZE as usize);

        let attr_addr = map_memory_anywhere(current_task, *PAGE_SIZE);
        let insns_addr = attr_addr.checked_add(size_of::<ProgLoadAttrPrefix>()).unwrap();
        let license_addr = insns_addr.checked_add(insns_size).unwrap();

        let attr = ProgLoadAttrPrefix {
            prog_type,
            insn_cnt: u32::try_from(code.len()).unwrap(),
            insns: insns_addr.ptr() as u64,
            license: license_addr.ptr() as u64,
        };
        current_task.write_object(UserRef::new(attr_addr), &attr)?;
        current_task.write_objects(UserRef::new(insns_addr), &raw_insns)?;
        current_task.write_memory(license_addr, license)?;

        let result = sys_bpf(
            current_task,
            bpf_cmd_BPF_PROG_LOAD,
            attr_addr,
            u32::try_from(size_of::<ProgLoadAttrPrefix>()).unwrap(),
        )?;
        Ok(FdNumber::from_raw(result.value() as i32))
    }

    #[::fuchsia::test]
    async fn test_sched_cls_verifier_errors_do_not_stub_without_bpf_v2() {
        spawn_kernel_with_features_and_run(
            async |current_task| {
                // Unchecked dereference of nullable `__sk_buff.sk` must fail verification with
                // EACCES rather than falling back to `BpfHandle::ProgramStub`.
                let unchecked_sk_prog = [
                    EbpfInstruction::new(
                        BPF_LDX | BPF_MEM | BPF_DW,
                        1,
                        1,
                        offset_of!(__sk_buff, __bindgen_anon_2.sk) as i16,
                        0,
                    ),
                    EbpfInstruction::new(
                        BPF_LDX | BPF_MEM | BPF_W,
                        0,
                        1,
                        offset_of!(bpf_sock, family) as i16,
                        0,
                    ),
                    EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
                    EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
                ];
                assert_eq!(
                    load_program_via_syscall(
                        current_task,
                        bpf_prog_type_BPF_PROG_TYPE_SCHED_CLS,
                        &unchecked_sk_prog,
                    ),
                    Err(errno!(EACCES))
                );

                // Structural verifier failure (unknown helper) must propagate EINVAL rather than
                // returning a stub FD.
                let unknown_helper_prog = [
                    EbpfInstruction::new(BPF_JMP | BPF_CALL, 0, 0, 0, 99999),
                    EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
                    EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
                ];
                assert_eq!(
                    load_program_via_syscall(
                        current_task,
                        bpf_prog_type_BPF_PROG_TYPE_SCHED_CLS,
                        &unknown_helper_prog,
                    ),
                    Err(errno!(EINVAL))
                );

                // A valid `BPF_PROG_TYPE_SCHED_CLS` program still loads as a real
                // `BpfHandle::Program`.
                let valid_prog = [
                    EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
                    EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
                ];
                let valid_fd = load_program_via_syscall(
                    current_task,
                    bpf_prog_type_BPF_PROG_TYPE_SCHED_CLS,
                    &valid_prog,
                )
                .expect("valid SCHED_CLS program should load");
                assert!(matches!(
                    get_bpf_object(current_task, valid_fd).expect("valid SCHED_CLS object"),
                    BpfHandle::Program(_)
                ));
                let _ = current_task.files().close(valid_fd);

                // `SockOps` and `Kprobe` still fall back to `BpfHandle::ProgramStub` when
                // `!bpf_v2`.
                for prog_type in
                    [bpf_prog_type_BPF_PROG_TYPE_SOCK_OPS, bpf_prog_type_BPF_PROG_TYPE_KPROBE]
                {
                    let stub_fd =
                        load_program_via_syscall(current_task, prog_type, &unknown_helper_prog)
                            .expect("stubbed program type should fall back to ProgramStub");
                    assert!(matches!(
                        get_bpf_object(current_task, stub_fd).expect("stubbed object"),
                        BpfHandle::ProgramStub(t) if t == prog_type
                    ));
                    let _ = current_task.files().close(stub_fd);
                }

                current_task.trigger_delayed_releaser();
                fuchsia_rcu::rcu_run_callbacks();
            },
            KernelFeatures { bpf_v2: false, ..Default::default() },
        )
        .await;
    }
}
