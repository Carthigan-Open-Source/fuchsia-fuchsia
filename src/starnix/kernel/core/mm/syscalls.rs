// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::{DesiredAddress, MappingName, MappingOptions, PAGE_SIZE, ProtectionFlags};
use crate::security;
use crate::task::{CurrentTask, confirm_fs_syscall_trace_if};
use crate::vfs::FdNumber;
use starnix_logging::{CATEGORY_STARNIX_MM, track_stub};
use starnix_uapi::errors::Errno;
use starnix_uapi::personality::PersonalityFlags;
use starnix_uapi::user_address::UserAddress;
use starnix_uapi::{
    MAP_ANONYMOUS, MAP_DENYWRITE, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_GROWSDOWN, MAP_LOCKED,
    MAP_NORESERVE, MAP_POPULATE, MAP_PRIVATE, MAP_SHARED, MAP_SHARED_VALIDATE, MAP_STACK, MAP_TYPE,
    errno, error,
};

#[cfg(target_arch = "x86_64")]
use starnix_uapi::MAP_32BIT;

// Returns any platform-specific mmap flags. This is a separate function because as of this writing
// "attributes on expressions are experimental."
#[cfg(target_arch = "x86_64")]
fn get_valid_platform_mmap_flags() -> u32 {
    MAP_32BIT
}
#[cfg(not(target_arch = "x86_64"))]
fn get_valid_platform_mmap_flags() -> u32 {
    0
}

/// Returns whether [`ProtectionFlags::READ`] implies [`ProtectionFlags::EXEC`] for
/// `current_task`, i.e. whether the [`PersonalityFlags::READ_IMPLIES_EXEC`] personality flag is
/// set.
///
/// `personality(2)`:
/// > READ_IMPLIES_EXEC (since Linux 2.6.8)
/// >        With this flag set, PROT_READ implies PROT_EXEC for mmap(2).
///
/// TODO(https://fxbug.dev/508555755): `READ_IMPLIES_EXEC` should be cleared when executing a
/// program with more privileges (e.g. set-user-ID, or with an SELinux domain transition).
fn read_implies_exec(current_task: &CurrentTask) -> bool {
    current_task.read().personality.contains(PersonalityFlags::READ_IMPLIES_EXEC)
}

pub fn do_mmap(
    current_task: &CurrentTask,
    addr: UserAddress,
    length: usize,
    prot: u32,
    flags: u32,
    fd: FdNumber,
    offset: u64,
) -> Result<UserAddress, Errno> {
    let mut prot_flags = ProtectionFlags::from_access_bits(prot).ok_or_else(|| {
        track_stub!(TODO("https://fxbug.dev/322874211"), "mmap parse protection", prot);
        errno!(EINVAL)
    })?;

    let file = if flags & MAP_ANONYMOUS != 0 {
        None
    } else {
        let file = current_task.get_file(fd)?;
        confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
        Some(file)
    };

    // With `READ_IMPLIES_EXEC`, `PROT_READ` implies `PROT_EXEC` (see personality(2)). Files that
    // cannot be executed (e.g. on a `noexec` mount), or whose `mmap()` can't map them executable
    // (e.g. binder or io_uring files), are still mapped, without `PROT_EXEC`.
    if prot_flags.contains(ProtectionFlags::READ)
        && read_implies_exec(current_task)
        && file.as_ref().is_none_or(|file| file.can_map_executable())
    {
        prot_flags |= ProtectionFlags::EXEC;
    }

    let map_type = flags & MAP_TYPE;
    if !matches!(map_type, MAP_PRIVATE | MAP_SHARED | MAP_SHARED_VALIDATE) {
        return error!(EINVAL);
    }
    // `MAP_SHARED_VALIDATE` is only accepted for file-backed mappings.
    if map_type == MAP_SHARED_VALIDATE && file.is_none() {
        return error!(EINVAL);
    }
    // `MAP_GROWSDOWN` is only allowed for private anonymous mappings. File-backed mappings with
    // `MAP_GROWSDOWN` are rejected in `FileObject::mmap()`, after file access checks.
    if flags & MAP_GROWSDOWN != 0 && file.is_none() && map_type != MAP_PRIVATE {
        return error!(EINVAL);
    }
    if length == 0 {
        return error!(EINVAL);
    }
    if offset % *PAGE_SIZE != 0 {
        return error!(EINVAL);
    }

    // Unsupported flags are only reported once the other arguments have been validated.
    let valid_flags: u32 = get_valid_platform_mmap_flags()
        | MAP_PRIVATE
        | MAP_SHARED
        | MAP_SHARED_VALIDATE
        | MAP_ANONYMOUS
        | MAP_FIXED
        | MAP_FIXED_NOREPLACE
        | MAP_POPULATE
        | MAP_NORESERVE
        | MAP_STACK
        | MAP_DENYWRITE
        | MAP_GROWSDOWN
        | MAP_LOCKED;
    if flags & !valid_flags != 0 {
        if map_type == MAP_SHARED_VALIDATE {
            return error!(EOPNOTSUPP);
        }
        track_stub!(TODO("https://fxbug.dev/322873638"), "mmap check flags", flags);
        return error!(EINVAL);
    }

    let page_size = *PAGE_SIZE as usize;
    let length_aligned =
        length.checked_add(page_size - 1).ok_or_else(|| errno!(ENOMEM))? & !(page_size - 1);
    let rlimit_as = current_task
        .thread_group()
        .get_rlimit(starnix_uapi::resource_limits::Resource::AS) as usize;
    let mm = current_task.mm()?;
    if rlimit_as != usize::MAX && mm.get_total_usage().saturating_add(length_aligned) > rlimit_as {
        return error!(ENOMEM);
    }

    // TODO(tbodt): should we consider MAP_NORESERVE?

    let addr = match (addr, flags & MAP_FIXED != 0, flags & MAP_FIXED_NOREPLACE != 0) {
        (UserAddress::NULL, false, false) => DesiredAddress::Any,
        (addr, false, false) => DesiredAddress::Hint(addr),
        (addr, _, true) => DesiredAddress::Fixed(addr),
        (addr, true, false) => DesiredAddress::FixedOverwrite(addr),
    };

    let memory_offset = if flags & MAP_ANONYMOUS != 0 { 0 } else { offset };

    let mut options = MappingOptions::empty();
    if flags & MAP_SHARED != 0 {
        options |= MappingOptions::SHARED;
    }
    if flags & MAP_ANONYMOUS != 0 {
        options |= MappingOptions::ANONYMOUS;
    }
    #[cfg(target_arch = "x86_64")]
    if flags & MAP_FIXED == 0 && flags & MAP_32BIT != 0 {
        options |= MappingOptions::LOWER_32BIT;
    }
    if flags & MAP_GROWSDOWN != 0 {
        options |= MappingOptions::GROWSDOWN;
    }
    if flags & MAP_POPULATE != 0 {
        options |= MappingOptions::POPULATE;
    }
    if flags & MAP_LOCKED != 0 {
        // The kernel isn't expected to return an error if locking fails with this flag, so for now
        // this implementation will always fail to lock memory even if mapping succeeds.
        track_stub!(TODO("https://fxbug.dev/406377606"), "MAP_LOCKED");
    }

    security::mmap_file(current_task, file.as_ref(), prot_flags, options)?;
    if let DesiredAddress::Fixed(addr) | DesiredAddress::FixedOverwrite(addr) = addr {
        if !addr.is_aligned(*PAGE_SIZE) {
            return error!(EINVAL);
        }
        security::mmap_addr(current_task, addr)?;
    }

    if flags & MAP_ANONYMOUS != 0 {
        fuchsia_trace::duration!(
            CATEGORY_STARNIX_MM,
            "AnonymousMmap",
            "prot" => prot,
            "map_fixed" => (flags & (MAP_FIXED | MAP_FIXED_NOREPLACE)) != 0,
        );
        let mm = current_task.mm()?;
        if options.contains(MappingOptions::SHARED) {
            mm.map_shared_anonymous(
                current_task.kernel(),
                addr,
                length,
                prot_flags,
                options,
                MappingName::None,
            )
        } else {
            mm.map_anonymous(addr, length, prot_flags, options, MappingName::None)
        }
    } else {
        let file = file.expect("file retrieved above for file-backed mapping");
        fuchsia_trace::duration!(
            CATEGORY_STARNIX_MM,
            "FileBackedMmap",
            "fs" => std::str::from_utf8(file.fs.name()).unwrap_or("<non-utf8>"),
            "prot" => prot,
            "map_fixed" => (flags & (MAP_FIXED | MAP_FIXED_NOREPLACE)) != 0,
        );
        // TODO(tbodt): maximize protection flags so that mprotect works
        file.mmap(current_task, addr, memory_offset, length, prot_flags, options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::{MemoryAccessor, MemoryAccessorExt};
    use crate::testing::{create_task, map_memory, spawn_kernel_and_run};
    use crate::vfs::buffers::{OutputBuffer, UserBuffersInputBuffer, UserBuffersOutputBuffer};
    use starnix_types::user_buffer::UserBuffer;
    use starnix_uapi::errors::EEXIST;
    use starnix_uapi::resource_limits::Resource;
    use starnix_uapi::{PROT_NONE, PROT_READ, uapi};

    #[::fuchsia::test]
    async fn test_mmap_with_colliding_hint() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE;

            let mapped_address = map_memory(&current_task, UserAddress::default(), page_size);
            match do_mmap(
                &current_task,
                mapped_address,
                page_size as usize,
                PROT_READ,
                MAP_PRIVATE | MAP_ANONYMOUS,
                FdNumber::from_raw(-1),
                0,
            ) {
                Ok(address) => {
                    assert_ne!(address, mapped_address);
                }
                error => {
                    panic!("mmap with colliding hint failed: {error:?}");
                }
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mmap_with_fixed_collision() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE;

            let mapped_address = map_memory(&current_task, UserAddress::default(), page_size);
            match do_mmap(
                &current_task,
                mapped_address,
                page_size as usize,
                PROT_READ,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                FdNumber::from_raw(-1),
                0,
            ) {
                Ok(address) => {
                    assert_eq!(address, mapped_address);
                }
                error => {
                    panic!("mmap with fixed collision failed: {error:?}");
                }
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mmap_with_fixed_noreplace_collision() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE;

            let mapped_address = map_memory(&current_task, UserAddress::default(), page_size);
            match do_mmap(
                &current_task,
                mapped_address,
                page_size as usize,
                PROT_READ,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                FdNumber::from_raw(-1),
                0,
            ) {
                Err(errno) => {
                    assert_eq!(errno, EEXIST);
                }
                result => {
                    panic!("mmap with fixed_noreplace collision failed: {result:?}");
                }
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mmap_growsdown_requires_private_mapping() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mmap_anonymous = |flags| {
                do_mmap(
                    &current_task,
                    UserAddress::default(),
                    page_size,
                    PROT_READ,
                    flags | MAP_ANONYMOUS,
                    FdNumber::from_raw(-1),
                    0,
                )
            };

            assert!(mmap_anonymous(MAP_PRIVATE | MAP_GROWSDOWN).is_ok());
            assert_eq!(mmap_anonymous(MAP_SHARED | MAP_GROWSDOWN), error!(EINVAL));
            assert_eq!(mmap_anonymous(MAP_SHARED_VALIDATE), error!(EINVAL));
            assert_eq!(mmap_anonymous(MAP_SHARED_VALIDATE | MAP_GROWSDOWN), error!(EINVAL));
        })
        .await;
    }

    #[cfg(target_arch = "x86_64")]
    #[::fuchsia::test]
    async fn test_map_32_bit() {
        use starnix_uapi::PROT_WRITE;

        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE;

            for _i in 0..256 {
                match do_mmap(
                    &current_task,
                    UserAddress::from(0),
                    page_size as usize,
                    PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS | MAP_32BIT,
                    FdNumber::from_raw(-1),
                    0,
                ) {
                    Ok(address) => {
                        let memory_end = address.ptr() + page_size as usize;
                        assert!(memory_end <= 0x80000000);
                    }
                    error => {
                        panic!("mmap with MAP_32BIT failed: {error:?}");
                    }
                }
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mmap_rlimit_as() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mmap_anonymous = |addr: UserAddress, length: usize, prot: u32, flags: u32| {
                do_mmap(
                    &current_task,
                    addr,
                    length,
                    prot,
                    MAP_PRIVATE | MAP_ANONYMOUS | flags,
                    FdNumber::from_raw(-1),
                    0,
                )
            };
            let any_address = UserAddress::default();

            // There is no limit by default.
            assert_eq!(
                current_task.thread_group().get_rlimit(Resource::AS),
                uapi::RLIM_INFINITY as u64
            );
            assert!(mmap_anonymous(any_address, 64 * page_size, PROT_READ, 0).is_ok());

            // Without a limit, mmap() doesn't lock the memory manager state to read the usage, so
            // a call that fails after the RLIMIT_AS check doesn't lock it at all. When it did, this
            // deadlocked (or tripped lockdep). `PROT_NONE` avoids the thread group lock that
            // `PROT_READ` takes for `READ_IMPLIES_EXEC`.
            {
                let _state = current_task.mm().unwrap().state.write();
                let unaligned_address = UserAddress::from((page_size + 1) as u64);
                assert_eq!(
                    mmap_anonymous(unaligned_address, page_size, PROT_NONE, MAP_FIXED),
                    error!(EINVAL)
                );
            }

            // With a limit, mappings that would make the address space exceed it fail.
            let usage = current_task.mm().unwrap().get_total_usage();
            current_task.thread_group().limits.lock().set(
                Resource::AS,
                uapi::rlimit {
                    rlim_cur: (usage + 2 * page_size) as u64,
                    rlim_max: uapi::RLIM_INFINITY as u64,
                },
            );
            assert!(mmap_anonymous(any_address, page_size, PROT_READ, 0).is_ok());
            assert_eq!(mmap_anonymous(any_address, 2 * page_size, PROT_READ, 0), error!(ENOMEM));
            assert!(mmap_anonymous(any_address, page_size, PROT_READ, 0).is_ok());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_process_vm_writev_pins_memory_manager() {
        spawn_kernel_and_run(async |current_task| {
            let target_task = create_task(current_task.kernel(), "target");
            let page_size = *PAGE_SIZE;
            let local_buf = map_memory(&current_task, UserAddress::default(), page_size);
            let target_buf = map_memory(&target_task, UserAddress::default(), page_size);

            let pattern = [0x42u8; 16];
            current_task.write_memory(local_buf, &pattern).expect("write local");

            let local_iov = UserBuffer { address: local_buf, length: pattern.len() };
            let remote_iov = UserBuffer { address: target_buf, length: pattern.len() };

            let mm1 = target_task.mm().unwrap();

            // Construct an output buffer pinned to target_task's initial MemoryManager (mm1).
            let mut output_buffer =
                UserBuffersOutputBuffer::syscall_new(&mm1, smallvec::smallvec![remote_iov])
                    .unwrap();

            // Simulate an execve in target_task: swap target_task's MemoryManager to mm2.
            let other_task = create_task(current_task.kernel(), "other");
            let mm2 = other_task.mm().unwrap();
            target_task.running_state().mm.update(mm2.clone());

            // Write through the pre-constructed output_buffer.
            let mut input_buffer =
                UserBuffersInputBuffer::unified_new(&current_task, smallvec::smallvec![local_iov])
                    .unwrap();
            assert_eq!(output_buffer.write_buffer(&mut input_buffer), Ok(pattern.len()));

            // The write affected mm1, NOT mm2 (target_buf is unmapped in mm2).
            assert_eq!(mm1.read_memory_to_array::<16>(target_buf).unwrap(), pattern);
            assert_eq!(mm2.read_memory_to_array::<16>(target_buf), error!(EFAULT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_process_vm_readv_pins_memory_manager() {
        spawn_kernel_and_run(async |current_task| {
            let target_task = create_task(current_task.kernel(), "target");
            let page_size = *PAGE_SIZE;
            let local_buf = map_memory(&current_task, UserAddress::default(), page_size);
            let target_buf = map_memory(&target_task, UserAddress::default(), page_size);

            let mm1 = target_task.mm().unwrap();
            let pattern = [0x5au8; 16];
            mm1.write_memory(target_buf, &pattern).expect("write target");

            let local_iov = UserBuffer { address: local_buf, length: pattern.len() };
            let remote_iov = UserBuffer { address: target_buf, length: pattern.len() };

            // Construct an input buffer pinned to target_task's initial MemoryManager (mm1).
            let mut input_buffer =
                UserBuffersInputBuffer::syscall_new(&mm1, smallvec::smallvec![remote_iov]).unwrap();

            // Simulate an execve in target_task: swap target_task's MemoryManager to mm2.
            let other_task = create_task(current_task.kernel(), "other");
            let mm2 = other_task.mm().unwrap();
            target_task.running_state().mm.update(mm2.clone());

            // Reading through the pre-constructed input_buffer reads from mm1, NOT mm2.
            let mut output_buffer =
                UserBuffersOutputBuffer::unified_new(&current_task, smallvec::smallvec![local_iov])
                    .unwrap();
            assert_eq!(output_buffer.write_buffer(&mut input_buffer), Ok(pattern.len()));
            assert_eq!(current_task.read_memory_to_array::<16>(local_buf).unwrap(), pattern);
        })
        .await;
    }
}
