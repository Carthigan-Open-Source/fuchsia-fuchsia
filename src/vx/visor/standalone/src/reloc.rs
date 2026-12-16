// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Minimal `#![no_std]` ELF64 static-PIE self-relocation (`DT_RELR`, `DT_REL`,
//! and `DT_RELA` `R_AARCH64_RELATIVE`) and `PT_GNU_RELRO` read-only protection
//! for standalone `PT_INTERP`-free binaries loaded directly by Fuchsia's `elf`
//! runner (`process_builder`).

use vx_zx::{Status, Vmar, VmarFlags};

const DT_NULL: usize = 0;
const DT_PLTRELSZ: usize = 2;
const DT_RELA: usize = 7;
const DT_RELASZ: usize = 8;
const DT_RELAENT: usize = 9;
const DT_REL: usize = 17;
const DT_RELSZ: usize = 18;
const DT_RELENT: usize = 19;
const DT_JMPREL: usize = 23;
const DT_RELRSZ: usize = 35;
const DT_RELR: usize = 36;

const ELF64_EHDR_SIZE: usize = 64;
const ELF64_PHDR_SIZE: usize = 56;
const ELF64_REL_SIZE: usize = 16;
const ELF64_RELA_SIZE: usize = 24;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const PT_GNU_RELRO: u32 = 0x6474_e552;
const R_AARCH64_RELATIVE: usize = 1027;

/// Failure reason returned by [`apply_self_relocs`].
#[repr(usize)]
#[derive(Copy, Clone, Eq, PartialEq)]
#[cfg_attr(not(target_arch = "aarch64"), derive(Debug))]
pub enum RelocError {
    /// `load_bias` was zero.
    ZeroLoadBias = 1,
    /// `dynamic_ptr` was null.
    NullDynamic = 2,
    /// `DT_RELRSZ` was not a multiple of `size_of::<usize>()`.
    MisalignedRelrSize = 3,
    /// A `DT_RELR` bitmap entry appeared before any base address entry.
    OrphanRelrBitmap = 4,
    /// `DT_RELA` was present with `DT_RELAENT != 24`.
    InvalidRelaEnt = 5,
    /// `DT_RELASZ` was not a multiple of `24`.
    MisalignedRelaSize = 6,
    /// Encountered a `DT_RELA` relocation type other than `R_AARCH64_RELATIVE`.
    UnsupportedRelaType = 7,
    /// `DT_REL` was present with `DT_RELENT != 16`.
    InvalidRelEnt = 8,
    /// `DT_RELSZ` was not a multiple of `16`.
    MisalignedRelSize = 9,
    /// Encountered a `DT_REL` relocation type other than `R_AARCH64_RELATIVE`.
    UnsupportedRelType = 10,
    /// Unexpected PLT relocations (`DT_JMPREL` / `DT_PLTRELSZ`) present in static PIE.
    UnsupportedJmpRel = 11,
}

/// Apply all `DT_RELR`, `DT_REL`, and `DT_RELA` (`R_AARCH64_RELATIVE`)
/// relocations described by `dynamic_ptr` (`_DYNAMIC`) relative to `load_bias`
/// (`&__ehdr_start` when the first `PT_LOAD` segment has `p_vaddr == 0`).
///
/// Fails closed with [`RelocError`] if `DT_JMPREL` / `DT_PLTRELSZ` is present,
/// if `DT_RELENT != 16` or `DT_RELAENT != 24`, if any `DT_REL` or `DT_RELA`
/// entry is not `R_AARCH64_RELATIVE`, or if `DT_RELR`/`DT_REL`/`DT_RELA`
/// metadata is malformed, rather than silently leaving slots unrelocated.
///
/// Must be called at the very start of `_start` before reading any
/// `.data.rel.ro` or GOT pointer when loaded without a dynamic linker.
///
/// # Safety
///
/// - `dynamic_ptr` must point to a valid `DT_NULL`-terminated array of
///   `(d_tag: usize, d_val: usize)` ELF64 `Dyn` entries.
/// - Every relocation target address `load_bias + offset` referenced by
///   `DT_RELR`, `DT_REL`, or `DT_RELA` must be writable for the duration of
///   this call (need not be `align_of::<usize>()`-aligned; all target
///   reads/writes use unaligned accesses, since `lld` can pack 2-byte-aligned
///   offsets into `DT_RELR` and arbitrary unaligned offsets into `DT_REL`).
/// - Must be called at most once per mapped image (applying `DT_RELR` or
///   `DT_REL` twice would add `load_bias` twice).
#[inline(never)]
pub unsafe fn apply_self_relocs(
    load_bias: usize,
    dynamic_ptr: *const usize,
) -> Result<(), RelocError> {
    if load_bias == 0 {
        return Err(RelocError::ZeroLoadBias);
    }
    if dynamic_ptr.is_null() {
        return Err(RelocError::NullDynamic);
    }

    let mut rela: usize = 0;
    let mut relasz: usize = 0;
    let mut relaent: usize = 0;
    let mut rel: usize = 0;
    let mut relsz: usize = 0;
    let mut relent: usize = 0;
    let mut relr: usize = 0;
    let mut relrsz: usize = 0;
    let mut jmprel: usize = 0;
    let mut pltrelsz: usize = 0;

    // SAFETY: Caller guarantees `dynamic_ptr` points to a valid `DT_NULL`-
    // terminated ELF64 dynamic table.
    unsafe {
        let mut p = dynamic_ptr;
        loop {
            let tag = p.read();
            if tag == DT_NULL {
                break;
            }
            let val = p.add(1).read();
            match tag {
                DT_RELA => rela = val,
                DT_RELASZ => relasz = val,
                DT_RELAENT => relaent = val,
                DT_REL => rel = val,
                DT_RELSZ => relsz = val,
                DT_RELENT => relent = val,
                DT_RELR => relr = val,
                DT_RELRSZ => relrsz = val,
                DT_JMPREL => jmprel = val,
                DT_PLTRELSZ => pltrelsz = val,
                _ => {}
            }
            p = p.add(2);
        }

        if jmprel != 0 || pltrelsz != 0 {
            return Err(RelocError::UnsupportedJmpRel);
        }

        if relr != 0 && relrsz != 0 {
            if (relrsz % core::mem::size_of::<usize>()) != 0 {
                return Err(RelocError::MisalignedRelrSize);
            }
            let mut rp = load_bias.wrapping_add(relr) as *const usize;
            let count = relrsz / core::mem::size_of::<usize>();
            let mut idx: usize = 0;
            let mut where_ptr: *mut usize = core::ptr::null_mut();
            while idx < count {
                let entry = rp.read();
                rp = rp.add(1);
                idx += 1;
                if (entry & 1) == 0 {
                    // `DT_RELR` encodes any even (2-byte-aligned) offset, so
                    // target slots may not be `align_of::<usize>()`-aligned.
                    where_ptr = load_bias.wrapping_add(entry) as *mut usize;
                    where_ptr.write_unaligned(where_ptr.read_unaligned().wrapping_add(load_bias));
                    where_ptr = where_ptr.add(1);
                } else {
                    if where_ptr.is_null() {
                        return Err(RelocError::OrphanRelrBitmap);
                    }
                    let mut bitmap = entry >> 1;
                    let mut bit: usize = 0;
                    while bitmap != 0 {
                        if (bitmap & 1) != 0 {
                            let slot = where_ptr.add(bit);
                            slot.write_unaligned(slot.read_unaligned().wrapping_add(load_bias));
                        }
                        bitmap >>= 1;
                        bit += 1;
                    }
                    where_ptr = where_ptr.add(63);
                }
            }
        }

        if rel != 0 && relsz != 0 {
            if relent != ELF64_REL_SIZE {
                return Err(RelocError::InvalidRelEnt);
            }
            if (relsz % ELF64_REL_SIZE) != 0 {
                return Err(RelocError::MisalignedRelSize);
            }
            let mut rp = load_bias.wrapping_add(rel) as *const usize;
            let count = relsz / ELF64_REL_SIZE;
            let mut idx: usize = 0;
            while idx < count {
                let r_offset = rp.read();
                let r_info = rp.add(1).read();
                if (r_info & 0xffff_ffff) != R_AARCH64_RELATIVE {
                    return Err(RelocError::UnsupportedRelType);
                }
                // `DT_REL` entries can target unaligned slots (e.g. packed
                // structs that `DT_RELR` cannot encode), so read/write
                // unaligned.
                let slot = load_bias.wrapping_add(r_offset) as *mut usize;
                let addend = slot.read_unaligned();
                slot.write_unaligned(load_bias.wrapping_add(addend));
                rp = rp.add(2);
                idx += 1;
            }
        }

        if rela != 0 && relasz != 0 {
            if relaent != ELF64_RELA_SIZE {
                return Err(RelocError::InvalidRelaEnt);
            }
            if (relasz % ELF64_RELA_SIZE) != 0 {
                return Err(RelocError::MisalignedRelaSize);
            }
            let mut ap = load_bias.wrapping_add(rela) as *const usize;
            let count = relasz / ELF64_RELA_SIZE;
            let mut idx: usize = 0;
            while idx < count {
                let r_offset = ap.read();
                let r_info = ap.add(1).read();
                let r_addend = ap.add(2).read();
                if (r_info & 0xffff_ffff) != R_AARCH64_RELATIVE {
                    return Err(RelocError::UnsupportedRelaType);
                }
                let slot = load_bias.wrapping_add(r_offset) as *mut usize;
                slot.write_unaligned(load_bias.wrapping_add(r_addend));
                ap = ap.add(3);
                idx += 1;
            }
        }
    }

    Ok(())
}

/// Apply static-PIE self-relocations via [`apply_self_relocs`] and trap
/// immediately (`brk #1` on AArch64) on any error.
///
/// # Safety
///
/// Same preconditions as [`apply_self_relocs`].
#[inline(never)]
pub unsafe fn apply_self_relocs_or_trap(load_bias: usize, dynamic_ptr: *const usize) {
    // SAFETY: Caller upholds `apply_self_relocs` preconditions.
    if unsafe { apply_self_relocs(load_bias, dynamic_ptr) }.is_err() {
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Trapping via `brk #1` immediately terminates the process before
        // any unrelocated pointer can be dereferenced.
        unsafe {
            core::arch::asm!("brk #1", options(noreturn));
        }
        #[cfg(not(target_arch = "aarch64"))]
        panic!("apply_self_relocs failed");
    }
}

/// Parse and validate the ELF64 header at `load_bias` and locate the
/// page-aligned `PT_GNU_RELRO` range `(addr, len)`.
///
/// Rounds the start address up and the end address down to `page_size` so no
/// byte outside `[p_vaddr, p_vaddr + p_memsz)` is ever marked read-only.
/// Returns `Ok(None)` when the ELF64 header is valid and no non-empty
/// page-aligned `PT_GNU_RELRO` segment is present (for example, `lld` omits
/// `PT_GNU_RELRO` even under `-z relro` when a binary has no RELRO sections),
/// or `Err(Status::INVALID_ARGS)` if `load_bias`, `page_size`, or the ELF64
/// header is invalid.
///
/// # Safety
///
/// When `load_bias != 0`, it must point to the readable mapped ELF64 header
/// and program header table of the running image.
unsafe fn parse_relro_range(
    load_bias: usize,
    page_size: usize,
) -> Result<Option<(usize, usize)>, Status> {
    if load_bias == 0 || page_size == 0 || (page_size & (page_size - 1)) != 0 {
        return Err(Status::INVALID_ARGS);
    }
    let ehdr = load_bias as *const u8;
    // SAFETY: Caller guarantees `load_bias` points to a readable ELF64 header
    // and its program header table.
    unsafe {
        if ehdr.read() != 0x7f
            || ehdr.add(1).read() != b'E'
            || ehdr.add(2).read() != b'L'
            || ehdr.add(3).read() != b'F'
            || ehdr.add(4).read() != ELFCLASS64
            || ehdr.add(5).read() != ELFDATA2LSB
        {
            return Err(Status::INVALID_ARGS);
        }
        let phoff = u64::from_le(core::ptr::read_unaligned(ehdr.add(32) as *const u64)) as usize;
        let phentsize =
            u16::from_le(core::ptr::read_unaligned(ehdr.add(54) as *const u16)) as usize;
        let phnum = u16::from_le(core::ptr::read_unaligned(ehdr.add(56) as *const u16)) as usize;
        if phentsize != ELF64_PHDR_SIZE || phoff < ELF64_EHDR_SIZE {
            return Err(Status::INVALID_ARGS);
        }
        let mut idx: usize = 0;
        while idx < phnum {
            let ph_off = idx
                .checked_mul(ELF64_PHDR_SIZE)
                .and_then(|o| phoff.checked_add(o))
                .ok_or(Status::INVALID_ARGS)?;
            let phdr = ehdr.add(ph_off);
            let p_type = u32::from_le(core::ptr::read_unaligned(phdr as *const u32));
            if p_type == PT_GNU_RELRO {
                let p_vaddr =
                    u64::from_le(core::ptr::read_unaligned(phdr.add(16) as *const u64)) as usize;
                let p_memsz =
                    u64::from_le(core::ptr::read_unaligned(phdr.add(40) as *const u64)) as usize;
                let raw_start = load_bias.checked_add(p_vaddr).ok_or(Status::INVALID_ARGS)?;
                let raw_end = raw_start.checked_add(p_memsz).ok_or(Status::INVALID_ARGS)?;
                let mask = page_size - 1;
                let start = raw_start.checked_add(mask).ok_or(Status::INVALID_ARGS)? & !mask;
                let end = raw_end & !mask;
                if end > start {
                    return Ok(Some((start, end - start)));
                }
                return Ok(None);
            }
            idx += 1;
        }
    }
    Ok(None)
}

/// Locate the page-aligned `PT_GNU_RELRO` protection range `(addr, len)` inside
/// the mapped ELF64 image starting at `load_bias` (`&__ehdr_start`).
///
/// Rounds the start address up and the end address down to `page_size` so no
/// byte outside `[p_vaddr, p_vaddr + p_memsz)` is ever marked read-only.
/// Returns `None` if no non-empty page-aligned `PT_GNU_RELRO` range is present
/// or if the ELF header is invalid.
///
/// # Safety
///
/// `load_bias` must point to the readable mapped ELF64 header and program
/// header table of the running image.
#[inline(never)]
pub unsafe fn find_relro_range(load_bias: usize, page_size: usize) -> Option<(usize, usize)> {
    // SAFETY: Caller guarantees `load_bias` points to a readable ELF64 header
    // and its program header table.
    unsafe { parse_relro_range(load_bias, page_size) }.ok().flatten()
}

/// Apply `ZX_VM_PERM_READ` to the mapped image's `PT_GNU_RELRO` segment inside
/// `vmar_root` after [`apply_self_relocs`] has finished writing `.data.rel.ro`
/// and GOT slots.
///
/// Fails closed with [`Status::INVALID_ARGS`] if `load_bias`, `page_size`, or
/// the ELF64 header is invalid. Returns `Ok(())` without calling
/// `zx_vmar_protect` when a valid ELF64 image contains no non-empty
/// page-aligned `PT_GNU_RELRO` segment (`lld` omits `PT_GNU_RELRO` even when
/// linked with `-z relro` if the image has no RELRO sections, e.g. a
/// zero-relocation release build).
///
/// # Safety
///
/// - `load_bias` must point to the running image's mapped ELF64 header, and
///   [`apply_self_relocs`] must have already completed.
/// - `vmar_root` must be the root VMAR owning the image's mapped segments.
#[inline(never)]
pub unsafe fn protect_relro(
    vmar_root: &Vmar,
    load_bias: usize,
    page_size: usize,
) -> Result<(), Status> {
    // SAFETY: Caller guarantees `load_bias` points to the mapped ELF64 header.
    let Some((start, len)) = (unsafe { parse_relro_range(load_bias, page_size) })? else {
        return Ok(());
    };
    // SAFETY: Relocations have completed; revoking write permission on RELRO
    // pages preserves read-only `.data.rel.ro` and GOT entries.
    unsafe { vmar_root.protect(start, len, VmarFlags::PERM_READ) }
}
