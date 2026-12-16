# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Tests for elf_info.py and elf_strip.py."""

import os
import struct
import tempfile
import unittest
from collections.abc import Sequence
from unittest import mock

from debug_symbols.tools import elf_strip
from debug_symbols.tools.pylib import elf_info

_ET_REL = 1
_PT_LOAD = 1
_ELF64_PHDR_SIZE = 56
_ELF64_SHDR_SIZE = 64
_NT_GNU_BUILD_ID = 3


def _make_gnu_build_id_note(build_id: bytes) -> bytes:
    name = b"GNU\x00"
    padded_desc = build_id + b"\x00" * ((4 - len(build_id) % 4) % 4)
    return struct.pack("<III", len(name), len(build_id), _NT_GNU_BUILD_ID) + (
        name + padded_desc
    )


def _make_elf64(
    e_type: int,
    *,
    program_header_types: Sequence[int] = (),
    include_section_header: bool = True,
    build_id: bytes | None = None,
) -> bytes:
    """Build a minimal little-endian ELF64 byte buffer for testing."""
    phdr_specs: list[tuple[int, bytes]] = [
        (p_type, b"") for p_type in program_header_types
    ]
    if build_id is not None:
        phdr_specs.append((elf_info.PT_NOTE, _make_gnu_build_id_note(build_id)))

    e_phnum = len(phdr_specs)
    e_phentsize = _ELF64_PHDR_SIZE if e_phnum > 0 else 0
    e_phoff = elf_info.ELF64_HEADER_SIZE if e_phnum > 0 else 0

    payload_offset = elf_info.ELF64_HEADER_SIZE + e_phnum * _ELF64_PHDR_SIZE
    payload = bytearray()
    phdrs = bytearray()
    for p_type, data in phdr_specs:
        data_offset = payload_offset + len(payload) if data else 0
        payload.extend(data)
        phdrs.extend(
            struct.pack(
                "<IIQQQQQQ",
                p_type,
                0,  # p_flags
                data_offset,
                0,  # p_vaddr
                0,  # p_paddr
                len(data),
                len(data),
                0,  # p_align
            )
        )

    if include_section_header:
        e_shoff = payload_offset + len(payload)
        e_shentsize = _ELF64_SHDR_SIZE
        e_shnum = 1
        shdrs = b"\x00" * _ELF64_SHDR_SIZE
    else:
        e_shoff = 0
        e_shentsize = 0
        e_shnum = 0
        shdrs = b""

    e_ident = (
        elf_info.ELFMAG
        + bytes((elf_info.ELFCLASS64, 1, 1))  # 64-bit, little-endian, version 1
        + b"\x00" * 9
    )
    header = e_ident + struct.pack(
        "<HHIQQQIHHHHHH",
        e_type,
        0x3E,  # e_machine (EM_X86_64)
        1,  # e_version
        0,  # e_entry
        e_phoff,
        e_shoff,
        0,  # e_flags
        elf_info.ELF64_HEADER_SIZE,
        e_phentsize,
        e_phnum,
        e_shentsize,
        e_shnum,
        0,  # e_shstrndx
    )
    return header + bytes(phdrs) + bytes(payload) + shdrs


class ElfInfoTest(unittest.TestCase):
    def test_is_executable(self) -> None:
        cases = (
            ("et_exec", elf_info.ET_EXEC, (_PT_LOAD,), True),
            (
                "pie_with_pt_interp",
                elf_info.ET_DYN,
                (_PT_LOAD, elf_info.PT_INTERP),
                True,
            ),
            (
                "shared_library_without_pt_interp",
                elf_info.ET_DYN,
                (_PT_LOAD,),
                False,
            ),
            ("relocatable_without_phdrs", _ET_REL, (), False),
            ("et_dyn_without_phdrs", elf_info.ET_DYN, (), False),
        )
        for name, e_type, phdr_types, expected in cases:
            with self.subTest(case=name):
                elf = elf_info.ElfInput.open_memory(
                    _make_elf64(e_type, program_header_types=phdr_types)
                ).ensure_elf64()
                assert elf is not None
                self.assertTrue(elf.has_sections())
                self.assertEqual(elf.is_executable(), expected)

    def test_get_build_id_without_program_headers(self) -> None:
        elf = elf_info.ElfInput.open_memory(
            _make_elf64(_ET_REL, program_header_types=())
        ).ensure_elf64()
        assert elf is not None
        self.assertEqual(elf.get_build_id(), "")


class ElfStripTest(unittest.TestCase):
    @mock.patch.object(elf_strip, "subprocess", autospec=True, spec_set=True)
    def test_strip_flag_selection(
        self, mock_subprocess: mock.MagicMock
    ) -> None:
        cases = (
            (
                "pie_bin",
                _make_elf64(
                    elf_info.ET_DYN,
                    program_header_types=(_PT_LOAD, elf_info.PT_INTERP),
                    build_id=b"\xab\xcd\xef\x01",
                ),
                "--strip-sections",
                "abcdef01",
            ),
            (
                "static_bin",
                _make_elf64(elf_info.ET_EXEC, program_header_types=(_PT_LOAD,)),
                "--strip-sections",
                None,
            ),
            (
                "libfoo.so",
                _make_elf64(
                    elf_info.ET_DYN,
                    program_header_types=(_PT_LOAD,),
                    build_id=b"\x12\x34\x56\x78",
                ),
                "--strip-all",
                "12345678",
            ),
        )
        for name, data, expected_flag, expected_build_id in cases:
            with self.subTest(case=name), tempfile.TemporaryDirectory() as tmp:
                mock_subprocess.check_call.reset_mock()
                src = os.path.join(tmp, name)
                dst = os.path.join(tmp, f"{name}_stripped")
                ids_txt = os.path.join(tmp, f"{name}.ids_txt")
                with open(src, "wb") as f:
                    f.write(data)

                rc = elf_strip.main(("/fake/llvm-objcopy", src, dst, ids_txt))

                self.assertEqual(rc, 0)
                mock_subprocess.check_call.assert_called_once()
                called_cmd = mock_subprocess.check_call.call_args.args[0]
                self.assertSequenceEqual(
                    called_cmd,
                    ("/fake/llvm-objcopy", expected_flag, src, dst),
                )
                with open(ids_txt) as f:
                    expected_ids = (
                        f"{expected_build_id} {src}\n"
                        if expected_build_id is not None
                        else ""
                    )
                    self.assertEqual(f.read(), expected_ids)

    @mock.patch.object(elf_strip, "subprocess", autospec=True, spec_set=True)
    def test_passthrough_without_objcopy(
        self, mock_subprocess: mock.MagicMock
    ) -> None:
        cases = (
            (
                "already_stripped",
                _make_elf64(
                    elf_info.ET_DYN,
                    program_header_types=(_PT_LOAD, elf_info.PT_INTERP),
                    include_section_header=False,
                ),
            ),
            ("data.txt", b"plain text resource\n"),
        )
        for name, data in cases:
            with self.subTest(case=name), tempfile.TemporaryDirectory() as tmp:
                mock_subprocess.check_call.reset_mock()
                src = os.path.join(tmp, name)
                dst = os.path.join(tmp, f"{name}_out")
                ids_txt = os.path.join(tmp, f"{name}.ids_txt")
                with open(src, "wb") as f:
                    f.write(data)

                rc = elf_strip.main(("/fake/llvm-objcopy", src, dst, ids_txt))

                self.assertEqual(rc, 0)
                mock_subprocess.check_call.assert_not_called()
                with open(dst, "rb") as f:
                    self.assertEqual(f.read(), data)
                with open(ids_txt) as f:
                    self.assertEqual(f.read(), "")


if __name__ == "__main__":
    unittest.main()
