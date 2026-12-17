# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for generate_symbol_index.py."""

import json
import pathlib
import struct
import tempfile
import unittest

import generate_symbol_index


def _make_elf64_with_build_id(build_id: bytes) -> bytes:
    """Construct a minimal valid ELF64 binary with a .note.gnu.build-id section."""
    name = b"GNU\x00"
    note = struct.pack("<III", len(name), len(build_id), 3) + name + build_id
    # Pad note to 4-byte boundary.
    while len(note) % 4 != 0:
        note += b"\x00"

    shstrtab = b"\x00.note.gnu.build-id\x00.shstrtab\x00"
    e_shoff = 64
    shdr_size = 64
    note_offset = e_shoff + 2 * shdr_size
    shstrtab_offset = note_offset + len(note)

    # ELF64 header (64 bytes).
    ehdr = bytearray(64)
    ehdr[0:4] = b"\x7fELF"
    ehdr[4] = 2  # ELFCLASS64
    ehdr[5] = 1  # ELFDATA2LSB
    ehdr[6] = 1  # EV_CURRENT
    struct.pack_into("<HHI", ehdr, 16, 2, 62, 1)  # ET_EXEC, EM_X86_64
    struct.pack_into("<Q", ehdr, 40, e_shoff)
    struct.pack_into("<HHH", ehdr, 58, shdr_size, 2, 1)

    # SHT_NOTE section header (index 0).
    note_shdr = struct.pack(
        "<IIQQQQIIQQ",
        1,  # sh_name (".note.gnu.build-id")
        7,  # SHT_NOTE
        0,  # sh_flags
        0,  # sh_addr
        note_offset,  # sh_offset
        len(note),  # sh_size
        0,  # sh_link
        0,  # sh_info
        4,  # sh_addralign
        0,  # sh_entsize
    )

    # SHT_STRTAB section header (index 1, e_shstrndx).
    strtab_shdr = struct.pack(
        "<IIQQQQIIQQ",
        len(b"\x00.note.gnu.build-id\x00"),  # sh_name (".shstrtab")
        3,  # SHT_STRTAB
        0,  # sh_flags
        0,  # sh_addr
        shstrtab_offset,  # sh_offset
        len(shstrtab),  # sh_size
        0,  # sh_link
        0,  # sh_info
        1,  # sh_addralign
        0,  # sh_entsize
    )

    return bytes(ehdr) + note_shdr + strtab_shdr + note + shstrtab


class GenerateSymbolIndexTest(unittest.TestCase):
    def test_stage_build_ids_and_write_symbol_index(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            build_id = bytes.fromhex("abcdef0123456789")
            elf_path = tmp_path / "test_bin"
            elf_path.write_bytes(_make_elf64_with_build_id(build_id))

            non_elf = tmp_path / "not_an_elf"
            non_elf.write_text("hello")

            build_id_dir = tmp_path / ".build-id"
            count = generate_symbol_index.stage_build_ids(
                [elf_path, non_elf], build_id_dir
            )
            self.assertEqual(count, 1)
            expected_debug = build_id_dir / "ab" / "cdef0123456789.debug"
            self.assertTrue(expected_debug.is_file())

            out_json = tmp_path / "symbol-index.json"
            generate_symbol_index.write_symbol_index(
                out_json, [".build-id", "clang/lib/debug/.build-id"]
            )
            parsed = json.loads(out_json.read_text())
            self.assertEqual(
                parsed["build_id_dirs"],
                [
                    {"path": ".build-id"},
                    {"path": "clang/lib/debug/.build-id"},
                ],
            )
            self.assertEqual(
                parsed["debuginfod"],
                [
                    {"url": "gs://fuchsia-artifacts/"},
                    {"url": "gs://fuchsia-public-artifacts-release/"},
                ],
            )


if __name__ == "__main__":
    unittest.main()
