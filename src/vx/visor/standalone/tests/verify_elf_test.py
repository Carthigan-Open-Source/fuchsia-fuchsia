# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Verifies ELF64 headers, program headers, and dynamic entries of standalone VX binaries."""

import argparse
import os
import pathlib
import struct
from collections.abc import Sequence

_ELF_MAGIC = b"\x7fELF"
_ELFCLASS64 = 2
_ELFDATA2LSB = 1
_ET_DYN = 3
_EM_AARCH64 = 183

_PT_LOAD = 1
_PT_DYNAMIC = 2
_PT_INTERP = 3
_PT_GNU_STACK = 0x6474E551
_PT_GNU_RELRO = 0x6474E552

_DT_NULL = 0
_DT_NEEDED = 1
_DT_PLTRELSZ = 2
_DT_RELA = 7
_DT_RELASZ = 8
_DT_RELAENT = 9
_DT_REL = 17
_DT_RELSZ = 18
_DT_RELENT = 19
_DT_JMPREL = 23
_DT_RELRSZ = 35

_ELF64_EHDR_FMT = "<16sHHIQQQIHHHHHH"
_ELF64_PHDR_FMT = "<IIQQQQQQ"
_ELF64_DYN_FMT = "<QQ"
_ELF64_REL_FMT = "<QQ"
_ELF64_REL_SIZE = 16
_ELF64_RELA_FMT = "<QQq"
_ELF64_RELA_SIZE = 24
_R_AARCH64_RELATIVE = 1027


def _resolve_runfile(rel_path: str) -> pathlib.Path:
    direct = pathlib.Path(rel_path)
    if direct.exists():
        return direct
    if (runfiles_dir := os.environ.get("RUNFILES_DIR")) is not None:
        candidate = pathlib.Path(runfiles_dir) / "_main" / rel_path
        if candidate.exists():
            return candidate
    raise FileNotFoundError(
        f"Could not locate {rel_path!r} directly or under RUNFILES_DIR"
    )


def _vaddr_to_file_offset(
    vaddr: int, size: int, load_segments: Sequence[tuple[int, int, int]]
) -> int:
    for seg_vaddr, seg_offset, seg_filesz in load_segments:
        if seg_vaddr <= vaddr and (vaddr + size) <= (seg_vaddr + seg_filesz):
            return seg_offset + (vaddr - seg_vaddr)
    raise AssertionError(
        f"Virtual range [{vaddr:#x}, {vaddr + size:#x}) not covered by any PT_LOAD segment"
    )


def _verify_standalone_elf(data: bytes, expected_stack_size: int):
    ehdr_size = struct.calcsize(_ELF64_EHDR_FMT)
    if len(data) < ehdr_size:
        raise AssertionError(f"ELF image too small: {len(data)} bytes")

    (
        e_ident,
        e_type,
        e_machine,
        _e_version,
        e_entry,
        e_phoff,
        _e_shoff,
        _e_flags,
        _e_ehsize,
        e_phentsize,
        e_phnum,
        _e_shentsize,
        _e_shnum,
        _e_shstrndx,
    ) = struct.unpack_from(_ELF64_EHDR_FMT, data, 0)

    if e_ident[:4] != _ELF_MAGIC:
        raise AssertionError(f"Invalid ELF magic: {e_ident[:4]!r}")
    if e_ident[4] != _ELFCLASS64 or e_ident[5] != _ELFDATA2LSB:
        raise AssertionError(
            f"Expected ELF64 little-endian, got class={e_ident[4]} data={e_ident[5]}"
        )
    if e_type != _ET_DYN:
        raise AssertionError(f"Expected ET_DYN static PIE (3), got {e_type}")
    if e_machine != _EM_AARCH64:
        raise AssertionError(
            f"Expected EM_AARCH64 ({_EM_AARCH64}), got {e_machine}"
        )
    if e_entry == 0:
        raise AssertionError("Expected non-zero ELF entry point (_start)")
    if e_phentsize != struct.calcsize(_ELF64_PHDR_FMT):
        raise AssertionError(f"Unexpected e_phentsize={e_phentsize}")

    load_segments = []
    dynamic_phdr = None
    relro_phdr = None
    gnu_stack_phdr = None

    for idx in range(e_phnum):
        ph_off = e_phoff + idx * e_phentsize
        (
            p_type,
            _p_flags,
            p_offset,
            p_vaddr,
            _p_paddr,
            p_filesz,
            p_memsz,
            _p_align,
        ) = struct.unpack_from(_ELF64_PHDR_FMT, data, ph_off)
        if p_type == _PT_INTERP:
            raise AssertionError(
                "Standalone VX binary must not contain a PT_INTERP segment"
            )
        if p_type == _PT_LOAD:
            load_segments.append((p_vaddr, p_offset, p_filesz))
        elif p_type == _PT_DYNAMIC:
            dynamic_phdr = (p_offset, p_filesz)
        elif p_type == _PT_GNU_RELRO:
            relro_phdr = (p_vaddr, p_memsz)
        elif p_type == _PT_GNU_STACK:
            gnu_stack_phdr = p_memsz

    if gnu_stack_phdr != expected_stack_size:
        raise AssertionError(
            f"Expected PT_GNU_STACK p_memsz={expected_stack_size}, got {gnu_stack_phdr}"
        )

    if dynamic_phdr is None:
        raise AssertionError(
            "Expected PT_DYNAMIC segment in static-PIE VX binary"
        )

    dyn_off, dyn_sz = dynamic_phdr
    dyn_step = struct.calcsize(_ELF64_DYN_FMT)
    rela_vaddr = 0
    rela_sz = 0
    rela_ent = 0
    rel_vaddr = 0
    rel_sz = 0
    rel_ent = 0
    relr_sz = 0

    for off in range(dyn_off, dyn_off + dyn_sz, dyn_step):
        d_tag, d_val = struct.unpack_from(_ELF64_DYN_FMT, data, off)
        if d_tag == _DT_NULL:
            break
        if d_tag == _DT_NEEDED:
            raise AssertionError(
                f"Standalone VX binary must have zero DT_NEEDED entries (found strtab offset {d_val})"
            )
        if d_tag in (_DT_JMPREL, _DT_PLTRELSZ) and d_val != 0:
            raise AssertionError(
                f"Standalone VX binary must have no PLT relocations (tag={d_tag}, val={d_val:#x})"
            )
        if d_tag == _DT_RELA:
            rela_vaddr = d_val
        elif d_tag == _DT_RELASZ:
            rela_sz = d_val
        elif d_tag == _DT_RELAENT:
            rela_ent = d_val
        elif d_tag == _DT_REL:
            rel_vaddr = d_val
        elif d_tag == _DT_RELSZ:
            rel_sz = d_val
        elif d_tag == _DT_RELENT:
            rel_ent = d_val
        elif d_tag == _DT_RELRSZ:
            relr_sz = d_val

    has_relocs = relr_sz != 0 or rel_sz != 0 or rela_sz != 0
    if relro_phdr is not None:
        if relro_phdr[1] == 0:
            raise AssertionError(
                "Expected non-empty PT_GNU_RELRO segment when present"
            )
    elif has_relocs:
        raise AssertionError(
            "Expected PT_GNU_RELRO segment when dynamic relocations are present"
        )

    if rel_vaddr != 0 and rel_sz != 0:
        if rel_ent != _ELF64_REL_SIZE:
            raise AssertionError(
                f"Expected DT_RELENT={_ELF64_REL_SIZE}, got {rel_ent}"
            )
        if rel_sz % _ELF64_REL_SIZE != 0:
            raise AssertionError(f"Unaligned DT_RELSZ={rel_sz}")
        rel_file_off = _vaddr_to_file_offset(
            rel_vaddr, rel_sz, tuple(load_segments)
        )
        for off in range(rel_file_off, rel_file_off + rel_sz, _ELF64_REL_SIZE):
            _r_offset, r_info = struct.unpack_from(_ELF64_REL_FMT, data, off)
            r_type = r_info & 0xFFFFFFFF
            if r_type != _R_AARCH64_RELATIVE:
                raise AssertionError(
                    f"Unsupported DT_REL relocation type {r_type}; expected R_AARCH64_RELATIVE ({_R_AARCH64_RELATIVE})"
                )

    if rela_vaddr != 0 and rela_sz != 0:
        if rela_ent != _ELF64_RELA_SIZE:
            raise AssertionError(
                f"Expected DT_RELAENT={_ELF64_RELA_SIZE}, got {rela_ent}"
            )
        if rela_sz % _ELF64_RELA_SIZE != 0:
            raise AssertionError(f"Unaligned DT_RELASZ={rela_sz}")
        rela_file_off = _vaddr_to_file_offset(
            rela_vaddr, rela_sz, tuple(load_segments)
        )
        for off in range(
            rela_file_off, rela_file_off + rela_sz, _ELF64_RELA_SIZE
        ):
            _r_offset, r_info, _r_addend = struct.unpack_from(
                _ELF64_RELA_FMT, data, off
            )
            r_type = r_info & 0xFFFFFFFF
            if r_type != _R_AARCH64_RELATIVE:
                raise AssertionError(
                    f"Unsupported DT_RELA relocation type {r_type}; expected R_AARCH64_RELATIVE ({_R_AARCH64_RELATIVE})"
                )


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--binary",
        required=True,
        help="Runfiles-relative path to the Fuchsia AArch64 standalone VX ELF.",
    )
    parser.add_argument(
        "--expected-stack-size",
        type=int,
        default=65536,
        help="Expected PT_GNU_STACK p_memsz in bytes.",
    )
    parsed = parser.parse_args()

    binary_path = _resolve_runfile(parsed.binary)
    _verify_standalone_elf(binary_path.read_bytes(), parsed.expected_stack_size)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
