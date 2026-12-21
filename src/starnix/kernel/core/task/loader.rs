// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::memory::MemoryObject;
use crate::mm::{
    DesiredAddress, MappingName, MappingOptions, MemoryAccessor, MemoryManager, PAGE_SIZE,
    ProtectionFlags, VMEX_RESOURCE,
};
use crate::security;
use crate::task::CurrentTask;
use crate::vdso::vdso_loader::ZX_TIME_VALUES_MEMORY;
use crate::vfs::{FdNumber, FileHandle, FileMapping, FileObject};
use process_builder::elf_load;
use starnix_logging::{log_error, log_warn};
use starnix_task_command::TaskCommand;
use starnix_types::math::round_up_to_system_page_size;
use starnix_types::thread_start_info::ThreadStartInfo;
use starnix_types::time::SCHEDULER_CLOCK_HZ;
use starnix_uapi::auth::Credentials;
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::UserAddress;
use starnix_uapi::{
    AT_BASE, AT_CLKTCK, AT_EGID, AT_ENTRY, AT_EUID, AT_EXECFN, AT_GID, AT_HWCAP, AT_HWCAP2,
    AT_NULL, AT_PAGESZ, AT_PHDR, AT_PHENT, AT_PHNUM, AT_RANDOM, AT_SECURE, AT_SYSINFO_EHDR, AT_UID,
    ENODEV, EPERM, errno, error, from_status_like_fdio,
};
use std::ffi::{CStr, CString};
use std::mem::size_of;
use std::ops::{Deref as _, RangeInclusive};
use std::sync::Arc;

#[derive(Debug)]
struct StackResult {
    stack_pointer: UserAddress,
    auxv_start: UserAddress,
    auxv_end: UserAddress,
    argv_start: UserAddress,
    argv_end: UserAddress,
    environ_start: UserAddress,
    environ_end: UserAddress,
}

const RANDOM_SEED_BYTES: usize = 16;

/// Required alignment of the stack pointer at program entry, mandated by the ABI.
const INITIAL_STACK_ALIGNMENT: usize = 16;

/// Linux maps the strings of the initial stack (argv, environ and the execve path) rounded up to a
/// page, plus a fixed slack below them. That area holds argc/argv/envp/auxv and the remainder
/// serves as initial headroom; the stack then grows on demand (MAP_GROWSDOWN).
const INITIAL_STACK_SLACK: usize = 128 * 1024;

/// Size of the strings written at the top of the initial stack. Each string includes its NUL
/// terminator, and the 8 zero bytes at the very top of the stack, above the strings, are counted
/// as well (see the `stack_size - 8` in `load_executable`).
fn get_initial_stack_strings_size(path: &CStr, argv: &[CString], environ: &[CString]) -> usize {
    argv.iter().map(|x| x.as_bytes_with_nul().len()).sum::<usize>()
        + environ.iter().map(|x| x.as_bytes_with_nul().len()).sum::<usize>()
        + path.to_bytes_with_nul().len()
        + size_of::<u64>()
}

/// Upper bound on the size of what is written below the strings: AT_RANDOM data,
/// argc, the argv and envp pointer tables, the auxv and the final alignment of the stack pointer.
fn get_initial_stack_pointer_area_size(
    argv: &[CString],
    environ: &[CString],
    auxv: &[(u32, u64)],
) -> usize {
    let auxv_entry_size = size_of::<u64>();
    let ptr_size = size_of::<*const u8>();
    // Entries pushed by populate_initial_stack on top of the given auxv: AT_EXECFN, AT_RANDOM and
    // AT_NULL, plus two spare entries.
    const EXTRA_AUXV_ENTRIES: usize = 5;
    RANDOM_SEED_BYTES
        + (/* argc = */1 + argv.len() + /* NULL = */ 1 + environ.len() + /* NULL = */ 1) * ptr_size
        + (auxv.len() + EXTRA_AUXV_ENTRIES) * 2 * auxv_entry_size
        + INITIAL_STACK_ALIGNMENT // Upper bound for the final alignment of the stack pointer.
}

fn populate_initial_stack(
    ma: &impl MemoryAccessor,
    path: &CStr,
    argv: &Vec<CString>,
    environ: &Vec<CString>,
    mut auxv: Vec<(u32, u64)>,
    original_stack_start_addr: UserAddress,
) -> Result<StackResult, Errno> {
    let mut stack_pointer = original_stack_start_addr;
    let write_stack = |data: &[u8], addr: UserAddress| ma.write_memory(addr, data);

    let argv_end = stack_pointer;
    for arg in argv.iter().rev() {
        stack_pointer = (stack_pointer - arg.as_bytes_with_nul().len())?;
        write_stack(arg.as_bytes_with_nul(), stack_pointer)?;
    }
    let argv_start = stack_pointer;

    let environ_end = stack_pointer;
    for env in environ.iter().rev() {
        stack_pointer = (stack_pointer - env.as_bytes_with_nul().len())?;
        write_stack(env.as_bytes_with_nul(), stack_pointer)?;
    }

    // TODO(https://fxbug.dev/380427153): Get rid of this probably and roll back r0, r1, r2 setting.
    let environ_start = stack_pointer;

    // Write the path used with execve.
    stack_pointer = (stack_pointer - path.to_bytes_with_nul().len())?;
    let execfn_addr = stack_pointer;
    write_stack(path.to_bytes_with_nul(), execfn_addr)?;

    let mut random_seed = [0; RANDOM_SEED_BYTES];
    starnix_crypto::cprng_draw(&mut random_seed);
    stack_pointer = (stack_pointer - random_seed.len())?;
    let random_seed_addr = stack_pointer;
    write_stack(&random_seed, random_seed_addr)?;

    auxv.push((AT_EXECFN, execfn_addr.ptr() as u64));
    auxv.push((AT_RANDOM, random_seed_addr.ptr() as u64));
    auxv.push((AT_NULL, 0));

    // After the remainder (argc/argv/environ/auxv) is pushed, the stack pointer must be 16 byte
    // aligned. This is required by the ABI and assumed by the compiler to correctly align SSE
    // operations. But this can't be done after it's pushed, since it has to be right at the top of
    // the stack. So we collect it all, align the stack appropriately now that we know the size,
    // and push it all at once.
    let mut main_data = vec![];
    // argc
    let argc: u64 = argv.len() as u64;
    main_data.extend_from_slice(&argc.to_ne_bytes());

    // argv
    const ZERO: [u8; 8] = [0; 8];
    let mut next_arg_addr = argv_start;
    for arg in argv {
        main_data.extend_from_slice(&next_arg_addr.ptr().to_ne_bytes());
        next_arg_addr = (next_arg_addr + arg.as_bytes_with_nul().len())?;
    }
    main_data.extend_from_slice(&ZERO);
    // environ
    let mut next_env_addr = environ_start;
    for env in environ {
        main_data.extend_from_slice(&next_env_addr.ptr().to_ne_bytes());
        next_env_addr = (next_env_addr + env.as_bytes_with_nul().len())?;
    }
    main_data.extend_from_slice(&ZERO);
    // auxv
    let auxv_start_offset = main_data.len();
    for (tag, val) in auxv {
        main_data.extend_from_slice(&(tag as u64).to_ne_bytes());
        main_data.extend_from_slice(&val.to_ne_bytes());
    }
    let auxv_end_offset = main_data.len();

    // Time to push.
    stack_pointer = (stack_pointer - main_data.len())?;
    stack_pointer = (stack_pointer - stack_pointer.ptr() % INITIAL_STACK_ALIGNMENT)?;
    write_stack(main_data.as_slice(), stack_pointer)?;
    let auxv_start = (stack_pointer + auxv_start_offset)?;
    let auxv_end = (stack_pointer + auxv_end_offset)?;

    Ok(StackResult {
        stack_pointer,
        auxv_start,
        auxv_end,
        argv_start,
        argv_end,
        environ_start,
        environ_end,
    })
}

struct LoadedElf {
    headers: elf_parse::Elf64Headers,
    file_base: usize,
    vaddr_bias: usize,
    length: usize,
}

// TODO: Improve the error reporting produced by this function by mapping ElfParseError to Errno more precisely.
fn elf_parse_error_to_errno(err: elf_parse::ElfParseError) -> Errno {
    log_warn!("elf parse error: {:?}", err);
    errno!(ENOEXEC)
}

// TODO: Improve the error reporting produced by this function by mapping ElfLoadError to Errno more precisely.
fn elf_load_error_to_errno(err: elf_load::ElfLoadError) -> Errno {
    log_warn!("elf load error: {:?}", err);
    errno!(EINVAL)
}

struct Mapper {
    file: Arc<FileMapping>,
    mm: Arc<MemoryManager>,

    /// The memory object holding the ELF file being loaded.
    ///
    /// `elf_load` maps most segments straight out of this VMO and only creates a writable clone
    /// for segments that need one. Segments that map this VMO can share this `MemoryObject`
    /// rather than each duplicating its handle.
    elf_memory: Arc<MemoryObject>,
}

impl elf_load::Mapper for Mapper {
    fn map(
        &self,
        vmar_offset: usize,
        vmo: &zx::Vmo,
        vmo_offset: u64,
        length: usize,
        vmar_flags: zx::VmarFlags,
    ) -> Result<usize, zx::Status> {
        let (memory, options) = if self.elf_memory.as_vmo() == Some(vmo) {
            // Non-writable ELF segments map the read-only `elf_memory` VMO directly; mark them
            // `LAZY_PRIVATE_FILE` so `mprotect(PROT_WRITE)` promotes them onto a copy-on-write
            // child VMO.
            (
                self.elf_memory.clone(),
                MappingOptions::ELF_BINARY | MappingOptions::LAZY_PRIVATE_FILE,
            )
        } else {
            (
                Arc::new(MemoryObject::from(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?)),
                MappingOptions::ELF_BINARY,
            )
        };
        self.mm
            .map_memory(
                DesiredAddress::Fixed(self.mm.base_addr.checked_add(vmar_offset).ok_or_else(
                    || {
                        log_error!(
                            "in elf load, addition overflow attempting to map at {:?} + {:#x}",
                            self.mm.base_addr,
                            vmar_offset
                        );
                        zx::Status::INVALID_ARGS
                    },
                )?),
                memory,
                vmo_offset,
                length,
                ProtectionFlags::from_vmar_flags(vmar_flags),
                options,
                MappingName::File(self.file.clone()),
            )
            .map_err(|e| {
                // TODO: Find a way to propagate this errno to the caller.
                log_error!("elf map error: {:?}", e);
                zx::Status::INVALID_ARGS
            })
            .map(|addr| addr.ptr())
    }
}

enum LoadElfUsage {
    MainElf,
    Interpreter,
}

/// Returns whether `[offset, offset + size)` lies within `0..=limit` without overflowing.
fn is_within_bounds(offset: u64, size: u64, limit: u64) -> bool {
    let Some(end) = offset.checked_add(size) else {
        return false;
    };
    end <= limit
}

fn parse_elf_headers(
    current_task: &CurrentTask,
    file: &FileHandle,
    memory: &MemoryObject,
) -> Result<elf_parse::Elf64Headers, Errno> {
    let vmo = memory.as_vmo().ok_or_else(|| errno!(ENOEXEC))?;
    let headers = elf_parse::Elf64Headers::from_vmo(vmo).map_err(elf_parse_error_to_errno)?;

    // `elf_parse` validates headers against the page-sized VMO and permits `phnum == 0`.
    // Verify that at least one program header is present and that the table fits within the
    // actual file size.
    let file_header = headers.file_header();
    if file_header.phnum == 0 {
        return error!(ENOEXEC);
    }
    let file_size = file.node().fetch_and_refresh_info(current_task)?.size as u64;
    let program_header_table_size = u64::from(file_header.phnum) * u64::from(file_header.phentsize);
    if !is_within_bounds(file_header.phoff as u64, program_header_table_size, file_size) {
        return error!(ENOEXEC);
    }

    Ok(headers)
}

/// Validates `PT_LOAD` segment arithmetic and address bounds before calling into
/// `process_builder::elf_load`, whose helpers perform unchecked page-rounding and offset
/// arithmetic and skip mapping zero-sized segments without validating their virtual addresses.
fn validate_elf_load_segments(
    headers: &elf_parse::Elf64Headers,
    elf_type: elf_parse::ElfType,
    mm: &MemoryManager,
) -> Result<(), Errno> {
    let page_size = *PAGE_SIZE as usize;
    for hdr in headers.program_headers_with_type(elf_parse::SegmentType::Load) {
        let memsz = usize::try_from(hdr.memsz).map_err(|_| errno!(ENOMEM))?;
        let seg_end = hdr.vaddr.checked_add(memsz).ok_or_else(|| errno!(ENOMEM))?;
        let page_aligned_end = round_up_to_system_page_size(seg_end).map_err(|_| errno!(ENOMEM))?;

        let page_offset = hdr.offset % page_size;
        if hdr.vaddr < page_offset {
            return error!(EINVAL);
        }
        // `elf_parse` enforces `filesz <= memsz`, and `hdr.vaddr >= page_offset` implies
        // `filesz + page_offset <= memsz + page_offset <= vaddr + memsz == seg_end`, so
        // `map_elf_segments`'s page-rounding arithmetic cannot overflow once `page_aligned_end`
        // succeeds.

        if elf_type == elf_parse::ElfType::Executable {
            if UserAddress::from_ptr(hdr.vaddr - page_offset) < mm.base_addr
                || UserAddress::from_ptr(hdr.vaddr) >= mm.maximum_valid_user_address
                || UserAddress::from_ptr(page_aligned_end) > mm.maximum_valid_user_address
            {
                return error!(ENOMEM);
            }
        }
    }
    Ok(())
}

fn load_elf(
    current_task: &CurrentTask,
    elf_file: Arc<FileMapping>,
    elf_memory: Arc<MemoryObject>,
    headers: elf_parse::Elf64Headers,
    mm: &Arc<MemoryManager>,
    usage: LoadElfUsage,
) -> Result<LoadedElf, Errno> {
    security::mmap_file(
        current_task,
        Some(elf_file.file()),
        ProtectionFlags::READ | ProtectionFlags::EXEC,
        MappingOptions::ELF_BINARY,
    )?;
    let vmo = elf_memory.as_vmo().ok_or_else(|| errno!(EINVAL))?;
    let elf_type = match headers.file_header().elf_type() {
        Ok(elf_type @ (elf_parse::ElfType::SharedObject | elf_parse::ElfType::Executable)) => {
            elf_type
        }
        _ => return error!(EINVAL),
    };
    validate_elf_load_segments(&headers, elf_type, mm)?;

    let elf_info = elf_load::loaded_elf_info(&headers);
    let length = elf_info.high.checked_sub(elf_info.low).ok_or_else(|| errno!(ENOMEM))?;
    let file_base = match elf_type {
        elf_parse::ElfType::SharedObject => {
            match usage {
                // Location of main position-independent executable is subject to ASLR
                LoadElfUsage::MainElf => mm.get_random_base_for_executable(length)?.ptr(),
                // Interpreter is mapped in the same range as regular `mmap` allocations.
                LoadElfUsage::Interpreter => mm
                    .state
                    .read()
                    .find_next_unused_range(length)
                    .ok_or_else(|| errno!(EINVAL))?
                    .ptr(),
            }
        }
        elf_parse::ElfType::Executable => elf_info.low,
        elf_parse::ElfType::Unknown
        | elf_parse::ElfType::Relocatable
        | elf_parse::ElfType::Core => unreachable!(),
    };
    let vaddr_bias = file_base.wrapping_sub(elf_info.low);
    let mapper = Mapper { file: elf_file, mm: mm.clone(), elf_memory: elf_memory.clone() };
    elf_load::map_elf_segments(vmo, &headers, &mapper, mm.base_addr.ptr(), vaddr_bias)
        .map_err(elf_load_error_to_errno)?;
    Ok(LoadedElf { headers, file_base, vaddr_bias, length })
}

/// Program state and parameters staged during an `execve` call.
pub struct ResolvedProgram {
    /// Current executable file handle, updated by [`resolve_executable()`] if `#!` scripts are followed.
    pub file: Arc<FileMapping>,
    /// Path string passed to `execve()`.
    path: CString,
    /// Arguments for the new process (rewritten if `#!` scripts are resolved).
    argv: Vec<CString>,
    /// Environment variables for the new process.
    environ: Vec<CString>,
    /// Staged [`Credentials`] for the new process.
    pub creds: Credentials,
    /// Whether secure execution mode (`AT_SECURE`) is required for the new process.
    pub secure_exec: bool,
    /// Parsed ELF binary details, populated by [`resolve_executable()`].
    elf: Option<ResolvedElf>,
}

impl ResolvedProgram {
    /// Creates a new [`ResolvedProgram`] initialized with the caller's credentials.
    pub fn new(
        current_task: &CurrentTask,
        file: Arc<FileMapping>,
        path: CString,
        argv: Vec<CString>,
        environ: Vec<CString>,
    ) -> Self {
        Self {
            file,
            path,
            argv,
            environ,
            creds: Credentials::clone(&current_task.current_creds()),
            secure_exec: false,
            elf: None,
        }
    }

    /// Returns the [`TaskCommand`] for the resolved program, extending the basename of `path` with
    /// `argv[0]` when possible.
    pub fn command_name(&self) -> TaskCommand {
        let name = TaskCommand::from_path_bytes(self.path.to_bytes());
        match self.argv.first() {
            Some(argv0) => name.with_argv0(argv0.as_bytes()),
            None => name,
        }
    }
}

/// Parsed ELF binary details for the main executable and optional dynamic linker.
struct ResolvedElf {
    /// Backing [`MemoryObject`] for the executable.
    memory: Arc<MemoryObject>,
    /// Parsed [`elf_parse::Elf64Headers`] for the executable.
    headers: elf_parse::Elf64Headers,
    /// Resolved dynamic linker (`PT_INTERP`), if specified in `headers`.
    interp: Option<ResolvedElfInterp>,
}

/// Resolved ELF dynamic linker (`PT_INTERP`).
struct ResolvedElfInterp {
    /// Opened [`FileMapping`] for the interpreter.
    file: Arc<FileMapping>,
    /// Backing [`MemoryObject`] for the interpreter.
    memory: Arc<MemoryObject>,
    /// Parsed [`elf_parse::Elf64Headers`] for the interpreter.
    headers: elf_parse::Elf64Headers,
}

// The magic bytes of a script file.
const HASH_BANG_SIZE: usize = 2;
const HASH_BANG: &[u8; HASH_BANG_SIZE] = b"#!";
const MAX_RECURSION_DEPTH: usize = 5;

/// Resolves [`ResolvedProgram::file`] into a validated ELF executable, following `#!` script
/// interpreters up to [`MAX_RECURSION_DEPTH`].
///
/// Updates [`ResolvedProgram::file`] and `resolved_program.argv` if scripts are followed, and
/// populates `resolved_program.elf`.
pub fn resolve_executable(
    current_task: &CurrentTask,
    resolved_program: &mut ResolvedProgram,
) -> Result<(), Errno> {
    let script_path = resolved_program.path.clone();
    resolve_executable_impl(
        current_task,
        resolved_program,
        script_path,
        /* recursion_depth = */ 0,
    )
}

/// Fetches executable memory for `execve(2)`, translating `ENODEV` to `ENOEXEC` and `EPERM` from
/// an `MS_NOEXEC` mount (on `file` or a backing file) to `EACCES` per `man 2 execve`.
fn get_executable_memory(
    current_task: &CurrentTask,
    file: &FileObject,
) -> Result<Arc<MemoryObject>, Errno> {
    // Keep backing files pinned across `get_memory()` so weak backing handles cannot expire
    // between the `MS_NOEXEC` check and any `EPERM` fallback.
    let backing_files = file.backing_files();
    // Re-evaluate live mount flags in `map_err()` because a concurrent `MS_REMOUNT | MS_NOEXEC`
    // during `get_memory()` can flip `can_exec()` from true to false.
    let is_noexec = || !file.can_exec() || backing_files.iter().any(|b| !b.can_exec());
    if is_noexec() {
        return error!(EACCES);
    }
    file.get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC).map_err(
        |e| {
            if e.code.error_code() == ENODEV {
                errno!(ENOEXEC)
            } else if e.code.error_code() == EPERM && is_noexec() {
                errno!(EACCES)
            } else {
                e
            }
        },
    )
}

/// Recursive helper for [`resolve_executable()`].
fn resolve_executable_impl(
    current_task: &CurrentTask,
    resolved_program: &mut ResolvedProgram,
    script_path: CString,
    recursion_depth: usize,
) -> Result<(), Errno> {
    if recursion_depth > MAX_RECURSION_DEPTH {
        return error!(ELOOP);
    }
    let file = resolved_program.file.file();
    let memory = get_executable_memory(current_task, file)?;
    let header = match memory.read_to_array::<u8, HASH_BANG_SIZE>(0) {
        Ok(header) => Ok(header),
        Err(zx::Status::OUT_OF_RANGE) => {
            // The file is empty, or it would have at least one page allocated to it.
            return error!(ENOEXEC);
        }
        Err(_) => return error!(EINVAL),
    }?;
    if &header == HASH_BANG {
        resolve_script(current_task, memory, resolved_program, script_path, recursion_depth)
    } else {
        resolved_program.elf = Some(resolve_elf(current_task, file, memory)?);
        Ok(())
    }
}

/// Resolves a #! script file into a validated executable ELF.
fn resolve_script(
    current_task: &CurrentTask,
    memory: Arc<MemoryObject>,
    resolved_program: &mut ResolvedProgram,
    script_path: CString,
    recursion_depth: usize,
) -> Result<(), Errno> {
    // All VMOs have sizes in multiple of the system page size, so as long as we only read a page or
    // less, we should never read past the end of the VMO.
    // Since Linux 5.1, the max length of the interpreter following the #! is 255.
    const HEADER_BUFFER_CAP: usize = 255 + HASH_BANG.len();
    let buffer = match memory.read_to_array::<u8, HEADER_BUFFER_CAP>(0) {
        Ok(b) => b,
        Err(_) => return error!(EINVAL),
    };

    let mut args = parse_interpreter_line(&buffer)?;
    let interpreter = current_task.open_file_for_exec(
        FdNumber::AT_FDCWD,
        args[0].as_bytes().into(),
        OpenFlags::empty(),
    )?;

    let next_script_path = args[0].clone();

    // Append the original script executable path as an argument.
    args.push(script_path);

    // Append the original arguments (minus argv[0]).
    args.extend(resolved_program.argv.drain(..).skip(1));

    resolved_program.file = interpreter;
    resolved_program.argv = args;

    // Recurse and resolve the interpreter executable
    resolve_executable_impl(current_task, resolved_program, next_script_path, recursion_depth + 1)
}

/// Parses a "#!" byte string and extracts CString arguments. The byte string must contain an
/// ASCII newline character or null-byte, or else it is considered truncated and parsing will fail.
/// If the byte string is empty or contains only whitespace, parsing fails.
/// If successful, the returned `Vec` will have at least one element (the interpreter path).

fn parse_interpreter_line(line: &[u8]) -> Result<Vec<CString>, Errno> {
    // Assuming the byte string starts with "#!", truncate the input to end at the first newline or
    // null-byte. If not found, assume the input was truncated and fail parsing.
    let end = line.iter().position(|&b| b == b'\n' || b == 0).ok_or_else(|| errno!(EINVAL))?;
    let line = &line[HASH_BANG.len()..end];

    // Skip whitespace at the start.
    let is_tab_or_space = |&b| b == b' ' || b == b'\t';
    let begin = line.iter().position(|b| !is_tab_or_space(b)).unwrap_or(0);
    let line = &line[begin..];

    // Split the byte string at the first whitespace character (or end of line). The first part
    // is the interpreter path.
    let first_whitespace = line.iter().position(is_tab_or_space).unwrap_or(line.len());
    let (interpreter, rest) = line.split_at(first_whitespace);
    if interpreter.is_empty() {
        return error!(ENOEXEC);
    }

    // The second part is the optional argument. Trim the leading and trailing whitespace, but
    // treat the middle as a single argument, even if whitespace is encountered.
    let begin = rest.iter().position(|b| !is_tab_or_space(b)).unwrap_or(rest.len());
    let end = rest.iter().rposition(|b| !is_tab_or_space(b)).map(|b| b + 1).unwrap_or(rest.len());
    let optional_arg = &rest[begin..end];

    // SAFETY: `CString::new` can only fail if it encounters a null-byte, which we've made sure
    // the input won't have.
    Ok(if optional_arg.is_empty() {
        vec![CString::new(interpreter).unwrap()]
    } else {
        vec![CString::new(interpreter).unwrap(), CString::new(optional_arg).unwrap()]
    })
}

/// Resolves a [`MemoryObject`] into a validated [`ResolvedElf`].
fn resolve_elf(
    current_task: &CurrentTask,
    file: &FileHandle,
    memory: Arc<MemoryObject>,
) -> Result<ResolvedElf, Errno> {
    let headers = parse_elf_headers(current_task, file, &memory)?;
    Ok(ResolvedElf { memory, headers, interp: None })
}

/// Opens and validates the ELF dynamic linker (`PT_INTERP`) for a [`ResolvedProgram`], if present.
pub fn resolve_elf_interpreter(
    current_task: &CurrentTask,
    resolved_program: &mut ResolvedProgram,
) -> Result<(), Errno> {
    let file_size = resolved_program.file.file().node().info().size as u64;
    let elf = resolved_program.elf.as_mut().ok_or_else(|| errno!(EINVAL))?;
    if let Some(interp_hdr) = elf
        .headers
        .program_header_with_type(elf_parse::SegmentType::Interp)
        .map_err(|_| errno!(EINVAL))?
    {
        // From <https://man7.org/linux/man-pages/man5/elf.5.html>:
        //
        //   PT_INTERP
        //          The array element specifies the location and size of a
        //          null-terminated path name to invoke as an interpreter.
        //
        // Reject segments smaller than 2 bytes (1 character plus NUL), exceeding `PATH_MAX`, or
        // extending past the end of the file.
        const VALID_PT_INTERP_FILESZ: RangeInclusive<u64> = 2..=(starnix_uapi::PATH_MAX as u64);
        if !VALID_PT_INTERP_FILESZ.contains(&interp_hdr.filesz)
            || !is_within_bounds(interp_hdr.offset as u64, interp_hdr.filesz, file_size)
        {
            return error!(ENOEXEC);
        }
        let interp_bytes = elf
            .memory
            .read_to_vec(interp_hdr.offset as u64, interp_hdr.filesz)
            .map_err(|status| from_status_like_fdio!(status))?;
        // Only consider the interpreter path up to the first NUL byte. Linux is observed to
        // require that the final byte of the buffer is always NUL, regardless of whether the path
        // was already terminated by a NUL earlier in the buffer, which we do not replicate.
        let interp_path = CStr::from_bytes_until_nul(&interp_bytes).map_err(|_| errno!(ENOEXEC))?;

        let interp_file = current_task.open_file_for_exec(
            FdNumber::AT_FDCWD,
            interp_path.to_bytes().into(),
            OpenFlags::empty(),
        )?;
        let interp_memory = get_executable_memory(current_task, interp_file.file())?;

        // From <https://man7.org/linux/man-pages/man2/execve.2.html>:
        //
        //   ELIBBAD
        //          An ELF interpreter was not in a recognized format.
        let interp_headers = parse_elf_headers(current_task, interp_file.file(), &interp_memory)
            .map_err(|_| errno!(ELIBBAD))?;

        elf.interp = Some(ResolvedElfInterp {
            file: interp_file,
            memory: interp_memory,
            headers: interp_headers,
        });
    }

    Ok(())
}

/// Maps a [`ResolvedProgram`] and its optional `PT_INTERP` dynamic linker into memory, and
/// initializes the stack.
pub fn load_executable(
    current_task: &CurrentTask,
    resolved_program: ResolvedProgram,
) -> Result<ThreadStartInfo, Errno> {
    let elf = resolved_program.elf.ok_or_else(|| errno!(EINVAL))?;
    let mm = current_task.mm()?;
    let main_elf = load_elf(
        current_task,
        resolved_program.file,
        elf.memory,
        elf.headers,
        &mm,
        LoadElfUsage::MainElf,
    )?;
    mm.initialize_brk_origin(
        UserAddress::from_ptr(main_elf.file_base)
            .checked_add(main_elf.length)
            .ok_or_else(|| errno!(EINVAL))?,
    )?;
    let interp_elf = elf
        .interp
        .map(|interp| {
            load_elf(
                current_task,
                interp.file,
                interp.memory,
                interp.headers,
                &mm,
                LoadElfUsage::Interpreter,
            )
        })
        .transpose()?;

    let entry_elf = interp_elf.as_ref().unwrap_or(&main_elf);
    let entry_addr = entry_elf.headers.file_header().entry.wrapping_add(entry_elf.vaddr_bias);
    let main_elf_entry = main_elf.headers.file_header().entry.wrapping_add(main_elf.vaddr_bias);
    let main_phdr = main_elf.file_base.wrapping_add(main_elf.headers.file_header().phoff);
    // For consistency with the loader, we wrap u64 then modulo the 3Gb limit
    // even though entry points would normally all be in the lower 1Gb.
    let entry = UserAddress::from_ptr(entry_addr);

    let vdso_memory = &current_task.kernel().vdso.memory;

    let vdso_size = vdso_memory.get_size();
    const VVAR_PROT_FLAGS: ProtectionFlags = ProtectionFlags::READ;

    let utc_clock_handle = crate::time::utc::duplicate_real_utc_clock_handle()
        .expect("clock should always be readable");
    let utc_clock = Arc::new(MemoryObject::from(utc_clock_handle));
    let utc_clock_size = utc_clock.get_size();

    // Map the time values VMO used by libfasttime. We map this right behind the vvar so that
    // userspace sees this as one big vvar block in memory. Leave `DONT_SPLIT` unset on this
    // initial reservation so the second and third parts can be overwritten below; the remaining
    // time values mapping is a single page.
    let time_values_size = ZX_TIME_VALUES_MEMORY.get_size();
    let time_values_address = mm.map_memory(
        DesiredAddress::Any,
        ZX_TIME_VALUES_MEMORY.clone(),
        0,
        (time_values_size as usize) + (utc_clock_size as usize) + (vdso_size as usize),
        VVAR_PROT_FLAGS,
        MappingOptions::DONT_EXPAND | MappingOptions::DONTDUMP,
        MappingName::Vvar,
    )?;

    // Overwrite the second part of the vvar mapping with the memory mapped UTC clock.
    let vvar_map_address = mm.map_memory(
        DesiredAddress::FixedOverwrite(
            (time_values_address + time_values_size).expect("vvar should always be mappable"),
        ),
        utc_clock,
        /*memory_offset=*/ 0u64,
        utc_clock_size as usize,
        VVAR_PROT_FLAGS,
        MappingOptions::DONT_EXPAND | MappingOptions::DONT_SPLIT | MappingOptions::DONTDUMP,
        MappingName::Vvar,
    )?;

    // Create a private clone of the starnix kernel vDSO.
    let vdso_clone = vdso_memory
        .create_child(zx::VmoChildOptions::SNAPSHOT_AT_LEAST_ON_WRITE, 0, vdso_size)
        .map_err(|status| from_status_like_fdio!(status))?;

    let vdso_executable = Arc::new(
        vdso_clone
            .replace_as_executable(&VMEX_RESOURCE)
            .map_err(|status| from_status_like_fdio!(status))?,
    );

    const VDSO_PROT_FLAGS: ProtectionFlags = ProtectionFlags::READ.union(ProtectionFlags::EXEC);

    // Overwrite the third part of the vvar mapping to contain the vDSO clone.
    let vdso_base_address = mm.map_memory(
        DesiredAddress::FixedOverwrite(
            (vvar_map_address + utc_clock_size).expect("vdso should always be mappable"),
        ),
        vdso_executable,
        0,
        vdso_size as usize,
        VDSO_PROT_FLAGS,
        MappingOptions::DONT_SPLIT | MappingOptions::DONT_EXPAND,
        MappingName::Vdso,
    )?;

    let auxv = {
        let creds = current_task.current_creds();
        let secure = if resolved_program.secure_exec { 1 } else { 0 };

        let hwcap = current_task.kernel().hwcaps.arch64;
        vec![
            (AT_PAGESZ, *PAGE_SIZE),
            (AT_CLKTCK, SCHEDULER_CLOCK_HZ as u64),
            (AT_UID, creds.uid as u64),
            (AT_EUID, creds.euid as u64),
            (AT_GID, creds.gid as u64),
            (AT_EGID, creds.egid as u64),
            (AT_PHDR, main_phdr as u64),
            (AT_PHENT, main_elf.headers.file_header().phentsize as u64),
            (AT_PHNUM, main_elf.headers.file_header().phnum as u64),
            (AT_BASE, interp_elf.map_or(0, |interp| interp.file_base as u64)),
            (AT_ENTRY, main_elf_entry as u64),
            (AT_SYSINFO_EHDR, vdso_base_address.into()),
            (AT_SECURE, secure),
            (AT_HWCAP, hwcap.hwcap as u64),
            (AT_HWCAP2, hwcap.hwcap2 as u64),
        ]
    };

    // Match Linux: the strings rounded up to a page, plus a fixed 128 KiB that contains the pointer
    // area and provides the initial headroom so normal startup does not immediately fault.
    // MAP_GROWSDOWN handles deeper stacks on demand. The pointer area can exceed the fixed slack for
    // very long argument lists, in which case it is sized to fit.
    let strings_size = round_up_to_system_page_size(get_initial_stack_strings_size(
        &resolved_program.path,
        &resolved_program.argv,
        &resolved_program.environ,
    ))?;
    let pointer_area_size = round_up_to_system_page_size(get_initial_stack_pointer_area_size(
        &resolved_program.argv,
        &resolved_program.environ,
        &auxv,
    ))?;
    let stack_size: usize = strings_size
        .checked_add(std::cmp::max(INITIAL_STACK_SLACK, pointer_area_size))
        .ok_or_else(|| errno!(E2BIG))?;

    let prot_flags = ProtectionFlags::READ | ProtectionFlags::WRITE;
    let stack_base = mm.map_stack(stack_size, prot_flags)?;

    let stack = (stack_base + (stack_size - 8))?;

    let stack = populate_initial_stack(
        current_task.deref(),
        &resolved_program.path,
        &resolved_program.argv,
        &resolved_program.environ,
        auxv,
        stack,
    )?;

    let mut mm_state = mm.state.write();
    mm_state.stack_start = stack.stack_pointer;
    mm_state.auxv_start = stack.auxv_start;
    mm_state.auxv_end = stack.auxv_end;
    mm_state.argv_start = stack.argv_start;
    mm_state.argv_end = stack.argv_end;
    mm_state.environ_start = stack.environ_start;
    mm_state.environ_end = stack.environ_end;

    let ptr_size: usize = size_of::<*const u8>();
    let envp = (stack.stack_pointer
        + ((resolved_program.argv.len() + 1 /* argc */ + 1/* NULL */) * ptr_size))?;
    Ok(ThreadStartInfo { entry, stack: stack.stack_pointer, environ: envp })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::MemoryAccessorExt;
    use crate::testing::spawn_kernel_and_run_with_pkgfs;
    use crate::vfs::{FdFlags, FsString, VecInputBuffer, new_memfd};
    use assert_matches::assert_matches;
    use starnix_uapi::seal_flags::SealFlags;
    use starnix_uapi::user_address::{UserCString, UserRef};
    use std::mem::MaybeUninit;
    use zerocopy::IntoBytes;

    const TEST_STACK_ADDR: UserAddress = UserAddress::const_from(0x3000_0000);

    struct StackVmo(zx::Vmo);

    impl StackVmo {
        fn address_to_offset(&self, addr: UserAddress) -> u64 {
            (addr - TEST_STACK_ADDR) as u64
        }
    }

    impl MemoryAccessor for StackVmo {
        fn read_memory<'a>(
            &self,
            _addr: UserAddress,
            _bytes: &'a mut [MaybeUninit<u8>],
        ) -> Result<&'a mut [u8], Errno> {
            todo!()
        }

        fn read_memory_partial_until_null_byte<'a>(
            &self,
            _addr: UserAddress,
            _bytes: &'a mut [MaybeUninit<u8>],
        ) -> Result<&'a mut [u8], Errno> {
            todo!()
        }

        fn read_memory_partial<'a>(
            &self,
            _addr: UserAddress,
            _bytes: &'a mut [MaybeUninit<u8>],
        ) -> Result<&'a mut [u8], Errno> {
            todo!()
        }

        fn write_memory(&self, addr: UserAddress, bytes: &[u8]) -> Result<usize, Errno> {
            self.0.write(bytes, self.address_to_offset(addr)).map_err(|_| errno!(EFAULT))?;
            Ok(bytes.len())
        }

        fn write_memory_partial(&self, _addr: UserAddress, _bytes: &[u8]) -> Result<usize, Errno> {
            todo!()
        }

        fn zero(&self, _addr: UserAddress, _length: usize) -> Result<usize, Errno> {
            todo!()
        }
    }

    #[::fuchsia::test]
    fn test_trivial_initial_stack() {
        let stack_vmo = StackVmo(zx::Vmo::create(0x4000).expect("VMO creation should succeed."));
        let original_stack_start_addr = (TEST_STACK_ADDR + 0x1000u64).expect("OOB memory access.");

        let path = CString::new(&b""[..]).unwrap();
        let argv = &vec![];
        let environ = &vec![];

        let stack_start_addr = populate_initial_stack(
            &stack_vmo,
            &path,
            argv,
            environ,
            vec![],
            original_stack_start_addr,
        )
        .expect("Populate initial stack should succeed.")
        .stack_pointer;

        let argc_size: usize = 8;
        let argv_terminator_size: usize = 8;
        let environ_terminator_size: usize = 8;
        let aux_execfn_terminator_size: usize = 8;
        let aux_execfn: usize = 16;
        let aux_random: usize = 16;
        let aux_null: usize = 16;
        let random_seed: usize = 16;

        let mut payload_size = argc_size
            + argv_terminator_size
            + environ_terminator_size
            + aux_execfn_terminator_size
            + aux_execfn
            + aux_random
            + aux_null
            + random_seed;
        if payload_size % 16 > 0 {
            payload_size += 16 - (payload_size % 16);
        }

        assert_eq!(
            stack_start_addr,
            (original_stack_start_addr - payload_size).expect("OOB memory access.")
        );
    }

    /// Checks that `get_initial_stack_pointer_area_size` is an upper bound on what
    /// `populate_initial_stack` actually writes below the strings, since `load_executable` relies
    /// on it to size the initial stack mapping.
    #[::fuchsia::test]
    fn test_initial_stack_size_bounds() {
        const STACK_SIZE: usize = 0x10000;
        let stack_vmo =
            StackVmo(zx::Vmo::create(STACK_SIZE as u64).expect("VMO creation should succeed."));
        // Use the `stack_size - 8` top-of-stack offset of `load_executable`.
        let original_stack_start_addr =
            (TEST_STACK_ADDR + (STACK_SIZE - size_of::<u64>())).expect("OOB memory access.");

        let path = CString::new("/system/bin/some_program").unwrap();
        let argv: Vec<CString> =
            (0..7).map(|i| CString::new(format!("argument-number-{i}")).unwrap()).collect();
        let environ: Vec<CString> =
            (0..13).map(|i| CString::new(format!("VARIABLE_{i}=value-{i}")).unwrap()).collect();
        let auxv: Vec<(u32, u64)> = vec![(AT_PAGESZ, 0x1000), (AT_CLKTCK, 100), (AT_UID, 1000)];

        let strings_size = get_initial_stack_strings_size(&path, &argv, &environ);
        let pointer_area_bound = get_initial_stack_pointer_area_size(&argv, &environ, &auxv);

        let result = populate_initial_stack(
            &stack_vmo,
            &path,
            &argv,
            &environ,
            auxv,
            original_stack_start_addr,
        )
        .expect("Populate initial stack should succeed.");

        let stack_top = (TEST_STACK_ADDR + STACK_SIZE).expect("OOB memory access.");
        let used = stack_top - result.stack_pointer;
        assert!(
            used <= strings_size + pointer_area_bound,
            "used {used:#x} bytes, bound is {strings_size:#x} + {pointer_area_bound:#x}"
        );
        assert_eq!(result.stack_pointer.ptr() % INITIAL_STACK_ALIGNMENT, 0);
    }

    fn exec_hello_starnix(current_task: &mut CurrentTask) -> Result<(), Errno> {
        let argv = vec![CString::new("data/tests/hello_starnix").unwrap()];
        let executable = current_task.open_file_for_exec(
            FdNumber::AT_FDCWD,
            argv[0].as_bytes().into(),
            OpenFlags::empty(),
        )?;
        current_task.exec(executable, argv[0].clone(), argv, vec![])?;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_load_hello_starnix() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            let path = CString::new("data/tests/hello_starnix").unwrap();
            let argv = vec![CString::new("/custom/hello_starnix_with_long_argv0").unwrap()];
            let executable = current_task
                .open_file_for_exec(FdNumber::AT_FDCWD, path.as_bytes().into(), OpenFlags::empty())
                .expect("failed to open executable");
            current_task.exec(executable, path, argv, vec![]).expect("failed to load executable");
            assert!(current_task.mm().unwrap().get_mapping_count() > 0);
            assert_eq!(current_task.command().as_bytes(), b"hello_starnix_with_long_argv0");
            assert_eq!(current_task.command().comm_name(), b"hello_starnix");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exec_empty_argv_injects_empty_string() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            let path = CString::new("data/tests/hello_starnix").unwrap();
            let executable = current_task
                .open_file_for_exec(FdNumber::AT_FDCWD, path.as_bytes().into(), OpenFlags::empty())
                .expect("failed to open executable");
            let environ = vec![CString::new("EXEC_TEST_MARKER=preserved").unwrap()];
            current_task
                .exec(executable, path, vec![], environ)
                .expect("failed to exec with empty argv");

            let (stack_start, argv_start, argv_end, environ_start, environ_end) = {
                let mm = current_task.mm().unwrap();
                let mm_state = mm.state.read();
                (
                    mm_state.stack_start,
                    mm_state.argv_start,
                    mm_state.argv_end,
                    mm_state.environ_start,
                    mm_state.environ_end,
                )
            };

            // Initial stack layout:
            //   [0]: argc == 1
            //   [1]: argv[0] -> "" (non-NULL, points to argv_start)
            //   [2]: argv[1] == NULL (terminates argv, must not alias envp[0])
            //   [3]: envp[0] -> "EXEC_TEST_MARKER=preserved" (points to environ_start)
            //   [4]: envp[1] == NULL
            let words: [u64; 5] = current_task
                .read_object(UserRef::new(stack_start))
                .expect("read initial stack words");
            assert_eq!(words[0], 1, "argc should be 1");
            assert_ne!(words[1], 0, "argv[0] must be non-NULL");
            assert_eq!(words[1], argv_start.ptr() as u64);
            assert_eq!(argv_end - argv_start, 1);
            assert_eq!(words[2], 0, "argv[1] must be NULL terminator");
            assert_eq!(words[3], environ_start.ptr() as u64);
            assert_eq!(environ_end - environ_start, b"EXEC_TEST_MARKER=preserved\0".len());
            assert_eq!(words[4], 0, "envp[1] must be NULL terminator");

            let argv0_str = current_task
                .read_c_string_to_vec(UserCString::new(UserAddress::from(words[1])), 64)
                .expect("read argv[0]");
            assert_eq!(argv0_str.as_slice(), b"");

            let envp0_str = current_task
                .read_c_string_to_vec(UserCString::new(UserAddress::from(words[3])), 64)
                .expect("read envp[0]");
            assert_eq!(envp0_str.as_slice(), b"EXEC_TEST_MARKER=preserved");

            assert_eq!(current_task.read_argv(64), Ok(vec![FsString::from("")]));
            assert_eq!(current_task.read_argv0(), Ok(FsString::from("")));
            assert_eq!(current_task.command().as_bytes(), b"hello_starnix");
            assert_eq!(current_task.command().comm_name(), b"hello_starnix");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exec_script_with_empty_argv() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            // Write a `#!` script into a memfd, then drop the writable handle so
            // `open_file_for_exec` succeeds without `ETXTBSY`.
            let script_ro = {
                let rw = new_memfd(
                    current_task,
                    b"empty_argv_script".into(),
                    SealFlags::empty(),
                    OpenFlags::RDWR,
                )
                .expect("new_memfd");
                let mut script_data = VecInputBuffer::new(b"#!data/tests/hello_starnix -opt\n");
                rw.write(current_task, &mut script_data).expect("write script");
                rw.name.open(current_task, OpenFlags::RDONLY).expect("reopen script read-only")
            };
            current_task.trigger_delayed_releaser();

            let script_fd =
                current_task.add_file(script_ro, FdFlags::empty()).expect("add script fd");
            let executable = current_task
                .open_file_for_exec(script_fd, "".into(), OpenFlags::empty())
                .expect("open script for exec");
            let script_path = CString::new("/tmp/test_script.sh").unwrap();
            current_task
                .exec(executable, script_path, vec![], vec![])
                .expect("exec script with empty argv");

            let stack_start = current_task.mm().unwrap().state.read().stack_start;
            let words: [u64; 5] = current_task
                .read_object(UserRef::new(stack_start))
                .expect("read script initial stack words");
            assert_eq!(words[0], 3, "argc should be [interpreter, opt, script_path]");
            assert_eq!(words[4], 0, "argv[3] must be NULL terminator");

            let read_arg = |addr: u64| {
                current_task
                    .read_c_string_to_vec(UserCString::new(UserAddress::from(addr)), 128)
                    .expect("read script arg")
            };
            assert_eq!(read_arg(words[1]).as_slice(), b"data/tests/hello_starnix");
            assert_eq!(read_arg(words[2]).as_slice(), b"-opt");
            assert_eq!(read_arg(words[3]).as_slice(), b"/tmp/test_script.sh");
            assert_eq!(
                current_task.read_argv(256),
                Ok(vec![
                    FsString::from("data/tests/hello_starnix"),
                    FsString::from("-opt"),
                    FsString::from("/tmp/test_script.sh"),
                ])
            );
        })
        .await;
    }

    // TODO(https://fxbug.dev/42072654): Figure out why this snapshot fails.
    #[fuchsia::test]
    async fn test_snapshot_hello_starnix() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            exec_hello_starnix(current_task).expect("failed to load executable");

            let current2 = current_task.clone_task_for_test(0, None);

            assert_eq!(
                current_task.mm().unwrap().get_mapping_count(),
                current2.mm().unwrap().get_mapping_count()
            );
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_parse_interpreter_line() {
        assert_matches!(parse_interpreter_line(b"#!"), Err(_));
        assert_matches!(parse_interpreter_line(b"#!\n"), Err(_));
        assert_matches!(parse_interpreter_line(b"#! \n"), Err(_));
        assert_matches!(parse_interpreter_line(b"#!/bin/bash"), Err(_));
        assert_eq!(
            parse_interpreter_line(b"#!/bin/bash\x00\n"),
            Ok(vec![CString::new("/bin/bash").unwrap()])
        );
        assert_eq!(
            parse_interpreter_line(b"#!/bin/bash\n"),
            Ok(vec![CString::new("/bin/bash").unwrap()])
        );
        assert_eq!(
            parse_interpreter_line(b"#!/bin/bash -e\n"),
            Ok(vec![CString::new("/bin/bash").unwrap(), CString::new("-e").unwrap()])
        );
        assert_eq!(
            parse_interpreter_line(b"#!/bin/bash -e \n"),
            Ok(vec![CString::new("/bin/bash").unwrap(), CString::new("-e").unwrap()])
        );
        assert_eq!(
            parse_interpreter_line(b"#!/bin/bash \t -e\n"),
            Ok(vec![CString::new("/bin/bash").unwrap(), CString::new("-e").unwrap()])
        );
        assert_eq!(
            parse_interpreter_line(b"#!/bin/bash -e -x\n"),
            Ok(vec![CString::new("/bin/bash").unwrap(), CString::new("-e -x").unwrap(),])
        );
        assert_eq!(
            parse_interpreter_line(b"#!/bin/bash -e  -x\t-l\n"),
            Ok(vec![CString::new("/bin/bash").unwrap(), CString::new("-e  -x\t-l").unwrap(),])
        );
        assert_eq!(
            parse_interpreter_line(b"#!/bin/bash\nfoobar"),
            Ok(vec![CString::new("/bin/bash").unwrap()])
        );
        assert_eq!(
            parse_interpreter_line(b"#! /bin/bash -e  -x\t-l\n"),
            Ok(vec![CString::new("/bin/bash").unwrap(), CString::new("-e  -x\t-l").unwrap(),])
        );
        assert_eq!(
            parse_interpreter_line(b"#!\t/bin/bash \t-l\n"),
            Ok(vec![CString::new("/bin/bash").unwrap(), CString::new("-l").unwrap(),])
        );
    }

    fn build_test_elf(
        elf_type: elf_parse::ElfType,
        phdrs: &[elf_parse::Elf64ProgramHeader],
    ) -> Vec<u8> {
        let page_size = *PAGE_SIZE as usize;
        let ehdr = elf_parse::Elf64FileHeader {
            ident: elf_parse::ElfIdent {
                magic: elf_parse::ELF_MAGIC,
                class: elf_parse::ElfClass::Elf64 as u8,
                data: elf_parse::NATIVE_ENCODING as u8,
                version: elf_parse::ElfVersion::Current as u8,
                osabi: 0,
                abiversion: 0,
                pad: [0; 7],
            },
            elf_type: elf_type as u16,
            machine: elf_parse::CURRENT_ARCH as u16,
            version: elf_parse::ElfVersion::Current as u32,
            entry: 0,
            phoff: size_of::<elf_parse::Elf64FileHeader>(),
            shoff: 0,
            flags: 0,
            ehsize: size_of::<elf_parse::Elf64FileHeader>() as u16,
            phentsize: size_of::<elf_parse::Elf64ProgramHeader>() as u16,
            phnum: phdrs.len() as u16,
            shentsize: 0,
            shnum: 0,
            shstrndx: 0,
        };
        let mut bytes = vec![0u8; page_size];
        bytes[..size_of::<elf_parse::Elf64FileHeader>()].copy_from_slice(ehdr.as_bytes());
        let mut offset = size_of::<elf_parse::Elf64FileHeader>();
        for phdr in phdrs {
            let end = offset + size_of::<elf_parse::Elf64ProgramHeader>();
            bytes[offset..end].copy_from_slice(phdr.as_bytes());
            offset = end;
        }
        bytes
    }

    fn exec_memfd_elf(current_task: &mut CurrentTask, elf_bytes: &[u8]) -> Result<(), Errno> {
        let elf_ro = {
            let rw =
                new_memfd(current_task, b"test_elf".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .expect("new_memfd");
            let mut data = VecInputBuffer::new(elf_bytes);
            rw.write(current_task, &mut data).expect("write test elf");
            rw.name.open(current_task, OpenFlags::RDONLY).expect("reopen test elf read-only")
        };
        current_task.trigger_delayed_releaser();

        let fd = current_task.add_file(elf_ro, FdFlags::empty()).expect("add test elf fd");
        let executable = current_task
            .open_file_for_exec(fd, "".into(), OpenFlags::empty())
            .expect("open test elf for exec");
        let path = CString::new("/tmp/test_elf").unwrap();
        current_task.exec(executable, path.clone(), vec![path], vec![])
    }

    fn test_load_phdr(
        vaddr: usize,
        offset: usize,
        filesz: u64,
        memsz: u64,
        flags: elf_parse::SegmentFlags,
        align: u64,
    ) -> elf_parse::Elf64ProgramHeader {
        elf_parse::Elf64ProgramHeader {
            segment_type: elf_parse::SegmentType::Load as u32,
            flags: flags.bits(),
            offset,
            vaddr,
            paddr: vaddr,
            filesz,
            memsz,
            align,
        }
    }

    fn test_code_phdr(vaddr: usize, page_size: u64) -> elf_parse::Elf64ProgramHeader {
        test_load_phdr(
            vaddr,
            0,
            page_size,
            page_size,
            elf_parse::SegmentFlags::READ | elf_parse::SegmentFlags::EXECUTE,
            page_size,
        )
    }

    fn test_zero_load_phdr(
        vaddr: usize,
        offset: usize,
        align: u64,
    ) -> elf_parse::Elf64ProgramHeader {
        test_load_phdr(vaddr, offset, 0, 0, elf_parse::SegmentFlags::READ, align)
    }

    #[::fuchsia::test]
    async fn test_exec_et_exec_rejects_high_zero_sized_pt_load() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            let page_size = *PAGE_SIZE;
            let phdrs = [
                test_code_phdr(0x400000, page_size),
                test_zero_load_phdr(0xffffff00_0000_0000, 0, page_size),
            ];
            let elf_bytes = build_test_elf(elf_parse::ElfType::Executable, &phdrs);
            assert_eq!(exec_memfd_elf(current_task, &elf_bytes), error!(ENOMEM));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exec_et_exec_rejects_top_page_zero_sized_pt_load() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            let page_size = *PAGE_SIZE;
            let phdrs = [
                test_code_phdr(0x400000, page_size),
                test_zero_load_phdr(0xffffffff_fffff800, 0, 0),
            ];
            let elf_bytes = build_test_elf(elf_parse::ElfType::Executable, &phdrs);
            assert_eq!(exec_memfd_elf(current_task, &elf_bytes), error!(ENOMEM));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exec_et_dyn_rejects_top_page_zero_sized_pt_load() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            let page_size = *PAGE_SIZE;
            let phdrs =
                [test_code_phdr(0, page_size), test_zero_load_phdr(0xffffffff_fffff800, 0, 0)];
            let elf_bytes = build_test_elf(elf_parse::ElfType::SharedObject, &phdrs);
            assert_eq!(exec_memfd_elf(current_task, &elf_bytes), error!(ENOMEM));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exec_et_exec_no_load_segments_succeeds() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            let phdrs = [elf_parse::Elf64ProgramHeader {
                segment_type: elf_parse::SegmentType::Unused as u32,
                ..Default::default()
            }];
            let elf_bytes = build_test_elf(elf_parse::ElfType::Executable, &phdrs);
            exec_memfd_elf(current_task, &elf_bytes)
                .expect("ET_EXEC with only PT_NULL should succeed");
            let mm = current_task.mm().unwrap();
            assert!(mm.state.read().brk_origin < mm.maximum_valid_user_address);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exec_rejects_vaddr_below_page_offset() {
        let phdrs = [test_zero_load_phdr(0, 1, 0)];
        for elf_type in [elf_parse::ElfType::Executable, elf_parse::ElfType::SharedObject] {
            let elf_bytes = build_test_elf(elf_type, &phdrs);
            spawn_kernel_and_run_with_pkgfs(async move |current_task| {
                assert_eq!(exec_memfd_elf(current_task, &elf_bytes), error!(EINVAL));
            })
            .await;
        }
    }

    #[::fuchsia::test]
    async fn test_exec_et_exec_rejects_zero_sized_pt_load_below_base_addr() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            let page_size = *PAGE_SIZE;
            let below_base = (current_task.mm().unwrap().base_addr - page_size).unwrap().ptr();
            let phdrs = [
                test_zero_load_phdr(below_base, 0, page_size),
                test_code_phdr(0x400000, page_size),
            ];
            let elf_bytes = build_test_elf(elf_parse::ElfType::Executable, &phdrs);
            assert_eq!(exec_memfd_elf(current_task, &elf_bytes), error!(ENOMEM));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exec_et_exec_rejects_zero_sized_pt_load_at_max_user_addr() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            let page_size = *PAGE_SIZE;
            let max_user_addr = current_task.mm().unwrap().maximum_valid_user_address.ptr();
            let phdrs = [
                test_code_phdr(0x400000, page_size),
                test_zero_load_phdr(max_user_addr, 0, page_size),
            ];
            let elf_bytes = build_test_elf(elf_parse::ElfType::Executable, &phdrs);
            assert_eq!(exec_memfd_elf(current_task, &elf_bytes), error!(ENOMEM));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exec_et_exec_rejects_pt_load_end_past_max_user_addr() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            let page_size = *PAGE_SIZE;
            let half_page = (page_size / 2) as usize;
            let max_user_addr = current_task.mm().unwrap().maximum_valid_user_address.ptr();
            let phdrs = [
                test_code_phdr(0x400000, page_size),
                test_load_phdr(
                    max_user_addr - half_page,
                    half_page,
                    0,
                    page_size,
                    elf_parse::SegmentFlags::READ,
                    page_size,
                ),
            ];
            let elf_bytes = build_test_elf(elf_parse::ElfType::Executable, &phdrs);
            assert_eq!(exec_memfd_elf(current_task, &elf_bytes), error!(ENOMEM));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exec_et_exec_rejects_unaligned_offset_at_base_addr() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            let base_addr = current_task.mm().unwrap().base_addr.ptr();
            let phdrs = [test_zero_load_phdr(base_addr, 1, 0)];
            let elf_bytes = build_test_elf(elf_parse::ElfType::Executable, &phdrs);
            assert_eq!(exec_memfd_elf(current_task, &elf_bytes), error!(ENOMEM));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exec_et_dyn_rejects_memsz_page_rounding_overflow() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            let page_size = *PAGE_SIZE;
            let phdrs = [test_load_phdr(
                0x800,
                0x800,
                0,
                u64::MAX - page_size + 1,
                elf_parse::SegmentFlags::READ,
                0,
            )];
            let elf_bytes = build_test_elf(elf_parse::ElfType::SharedObject, &phdrs);
            assert_eq!(exec_memfd_elf(current_task, &elf_bytes), error!(ENOMEM));
        })
        .await;
    }
}
