#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Host validation tests for debian_guest build-image.sh and sideload_kernel.sh."""

import argparse
import collections.abc
import hashlib
import hmac
import json
import lzma
import os
import pathlib
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import unittest

_SCRIPTS_DIR = pathlib.Path(__file__).resolve().parent

_SNAPSHOT_BASE = "https://snapshot.debian.org/archive/debian/20260315T022902Z"
_AMD64_POOL_REL = (
    "pool/main/l/linux-signed-amd64/"
    "linux-image-6.1.123-amd64_6.1.123-1_amd64.deb"
)
_ARM64_POOL_REL = (
    "pool/main/l/linux-signed-arm64/"
    "linux-image-6.1.123-arm64_6.1.123-1_arm64.deb"
)
_AMD64_URL = f"{_SNAPSHOT_BASE}/{_AMD64_POOL_REL}"
_ARM64_URL = f"{_SNAPSHOT_BASE}/{_ARM64_POOL_REL}"
_VALID_SHA256 = "a" * 64


def _write_executable(path: pathlib.Path, content: str) -> None:
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def _mpi(value: int) -> bytes:
    raw = value.to_bytes((value.bit_length() + 7) // 8, "big") if value else b""
    return struct.pack(">H", value.bit_length()) + raw


def _openpgp_packet(tag: int, body: bytes) -> bytes:
    if len(body) < 256:
        header = bytes([0x80 | (tag << 2), len(body)])
    elif len(body) < 65536:
        header = bytes([0x80 | (tag << 2) | 1]) + struct.pack(">H", len(body))
    else:
        header = bytes([0x80 | (tag << 2) | 2]) + struct.pack(">I", len(body))
    return header + body


def _rsa_sign_openpgp_v4(
    n: int,
    d: int,
    key_id: bytes,
    data: bytes,
    sig_type: int = 0x00,
    created: int = 1700000000,
) -> bytes:
    """Create a minimal RFC 4880 v4 RSA-SHA256 signature packet."""
    hashed_sub = bytes([5, 2]) + struct.pack(">I", created)
    unhashed_sub = bytes([9, 16]) + key_id
    prefix = (
        bytes([4, sig_type, 1, 8])
        + struct.pack(">H", len(hashed_sub))
        + hashed_sub
    )
    trailer = bytes([4, 0xFF]) + struct.pack(">I", len(prefix))
    digest = hashlib.sha256(data + prefix + trailer).digest()
    digest_info = (
        bytes.fromhex("3031300d060960864801650304020105000420") + digest
    )
    key_bytes = (n.bit_length() + 7) // 8
    padded = (
        b"\x00\x01"
        + b"\xff" * (key_bytes - len(digest_info) - 3)
        + b"\x00"
        + digest_info
    )
    sig_int = pow(int.from_bytes(padded, "big"), d, n)
    body = (
        prefix
        + struct.pack(">H", len(unhashed_sub))
        + unhashed_sub
        + digest[:2]
        + _mpi(sig_int)
    )
    return _openpgp_packet(2, body)


def _parse_openssl_hex(text: str, field: str) -> int:
    chunks: list[str] = []
    in_field = False
    for line in text.splitlines():
        if line.startswith(f"{field}:"):
            in_field = True
            continue
        if in_field:
            if line.startswith("    "):
                chunks.append(line.strip())
            else:
                break
    return int("".join(chunks).replace(":", ""), 16)


class _SigningKey:
    """Ephemeral OpenPGP v4 RSA-2048 key (via openssl) or HMAC fallback."""

    def __init__(self, use_real_gpgv: bool) -> None:
        self.use_real_gpgv = use_real_gpgv
        self._n = 0
        self._d = 0
        self._key_id = b""
        self._hmac_secret = b""
        if use_real_gpgv:
            with tempfile.TemporaryDirectory() as td:
                pem = pathlib.Path(td) / "key.pem"
                subprocess.run(
                    [
                        "openssl",
                        "genpkey",
                        "-algorithm",
                        "RSA",
                        "-pkeyopt",
                        "rsa_keygen_bits:2048",
                        "-out",
                        str(pem),
                    ],
                    check=True,
                    stderr=subprocess.DEVNULL,
                )
                text = subprocess.check_output(
                    ["openssl", "pkey", "-in", str(pem), "-text", "-noout"],
                    text=True,
                )
            self._n = _parse_openssl_hex(text, "modulus")
            self._d = _parse_openssl_hex(text, "privateExponent")
            created = 1700000000
            pub_body = (
                bytes([4])
                + struct.pack(">I", created)
                + bytes([1])
                + _mpi(self._n)
                + _mpi(65537)
            )
            fpr = hashlib.sha1(
                b"\x99" + struct.pack(">H", len(pub_body)) + pub_body
            ).digest()
            self._key_id = fpr[-8:]
            uid = b"Debian Guest Test <test@example.invalid>"
            self_data = (
                b"\x99"
                + struct.pack(">H", len(pub_body))
                + pub_body
                + b"\xb4"
                + struct.pack(">I", len(uid))
                + uid
            )
            self_sig = _rsa_sign_openpgp_v4(
                self._n,
                self._d,
                self._key_id,
                self_data,
                sig_type=0x13,
                created=created,
            )
            self.keyring_bytes = (
                _openpgp_packet(6, pub_body)
                + _openpgp_packet(13, uid)
                + self_sig
            )
        else:
            self._hmac_secret = os.urandom(32)
            self.keyring_bytes = self._hmac_secret

    def sign(self, data: bytes) -> bytes:
        if self.use_real_gpgv:
            return _rsa_sign_openpgp_v4(self._n, self._d, self._key_id, data)
        return hmac.new(self._hmac_secret, data, hashlib.sha256).digest()


@unittest.skipIf(os.geteuid() == 0, "build-image.sh rejects root execution")
class BuildImageTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp_dir = pathlib.Path(
            self.enterContext(tempfile.TemporaryDirectory())
        ).resolve()
        self.fake_bin = self.tmp_dir / "bin"
        self.fake_bin.mkdir()
        self.debos_log = self.tmp_dir / "debos.json"
        for tool in ("zerofree", "qemu-img", "fstrim"):
            _write_executable(self.fake_bin / tool, "#!/bin/sh\nexit 0\n")
        _write_executable(
            self.fake_bin / "debos",
            f"""#!{sys.executable}
import json, os, pathlib, sys
with open({str(self.debos_log)!r}, "w", encoding="utf-8") as f:
    json.dump({{"argv": sys.argv[1:], "cwd": os.getcwd()}}, f)
for name in ("vmlinuz", "initrd.img", "rootfs.qcow2"):
    pathlib.Path(name).write_text(f"fake-{{name}}", encoding="utf-8")
""",
        )
        self.script = _SCRIPTS_DIR / "build-image.sh"

    def _run(
        self,
        args: collections.abc.Sequence[str],
        cwd: pathlib.Path | None = None,
        tmpdir: str | None = None,
    ) -> subprocess.CompletedProcess[str]:
        env = os.environ | {
            "PATH": f"{self.fake_bin}:{os.environ.get('PATH', '')}",
            "TMPDIR": str(self.tmp_dir) if tmpdir is None else tmpdir,
        }
        return subprocess.run(
            ["bash", str(self.script), *args],
            cwd=str(cwd or self.tmp_dir),
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )

    def test_rejects_missing_args(self) -> None:
        res = self._run((str(self.tmp_dir / "out"),))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("usage:", res.stderr)

    def test_rejects_empty_output_dir(self) -> None:
        res = self._run(("", "x64"))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("output directory must not be empty", res.stderr)

    def test_rejects_unknown_arch(self) -> None:
        res = self._run((str(self.tmp_dir / "out"), "mips"))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("usage:", res.stderr)

    def test_rejects_disable_fakemachine(self) -> None:
        res = self._run(
            (str(self.tmp_dir / "out"), "x64", "--disable-fakemachine")
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("--disable-fakemachine is disallowed", res.stderr)

    def test_rejects_empty_sideload_flags(self) -> None:
        cases = (
            (("--sideload-kernel", ""), "--sideload-kernel must not be empty"),
            (
                ("--sideload-kernel", "", "--sideload-kernel-sha256", ""),
                "--sideload-kernel must not be empty",
            ),
            (
                ("--sideload-kernel-sha256", ""),
                "--sideload-kernel-sha256 must not be empty",
            ),
            (
                (
                    "--sideload-kernel",
                    _AMD64_URL,
                    "--sideload-kernel-sha256",
                    "",
                ),
                "--sideload-kernel-sha256 must not be empty",
            ),
            (
                ("--sideload-kernel-suite", ""),
                "--sideload-kernel-suite must not be empty",
            ),
            (
                (
                    "--sideload-kernel",
                    _AMD64_URL,
                    "--sideload-kernel-sha256",
                    _VALID_SHA256,
                    "--sideload-kernel-suite",
                    "",
                ),
                "--sideload-kernel-suite must not be empty",
            ),
        )
        for extra_args, expected_err in cases:
            with self.subTest(extra_args=extra_args):
                res = self._run((str(self.tmp_dir / "out"), "x64", *extra_args))
                self.assertNotEqual(res.returncode, 0)
                self.assertIn(expected_err, res.stderr)

    def test_rejects_mismatched_sideload_flag_pairs(self) -> None:
        cases = (
            ("--sideload-kernel",),
            ("--sideload-kernel", _AMD64_URL),
            ("--sideload-kernel-sha256", _VALID_SHA256),
            ("--sideload-kernel-suite", "bookworm"),
        )
        for extra_args in cases:
            with self.subTest(extra_args=extra_args):
                res = self._run((str(self.tmp_dir / "out"), "x64", *extra_args))
                self.assertNotEqual(res.returncode, 0)

    def test_rejects_invalid_sideload_values(self) -> None:
        bad_cases = (
            (
                "http://snapshot.debian.org/archive/debian/20260315T022902Z/"
                + _AMD64_POOL_REL,
                _VALID_SHA256,
                "bookworm",
                "x64",
            ),
            (
                f"https://example.com/{_AMD64_POOL_REL}",
                _VALID_SHA256,
                "bookworm",
                "x64",
            ),
            (
                _AMD64_URL.replace("6.1.123", "6.1..123"),
                _VALID_SHA256,
                "bookworm",
                "x64",
            ),
            (_ARM64_URL, _VALID_SHA256, "bookworm", "x64"),
            (_AMD64_URL, "not-a-sha256", "bookworm", "x64"),
            (_AMD64_URL, "g" * 64, "bookworm", "x64"),
            (_AMD64_URL, _VALID_SHA256, "Bookworm", "x64"),
            (_AMD64_URL + "\nextra", _VALID_SHA256, "bookworm", "x64"),
            (_AMD64_URL, _VALID_SHA256 + "\n", "bookworm", "x64"),
            (_AMD64_URL, _VALID_SHA256, "bookworm\n", "x64"),
        )
        for url, sha, suite, arch in bad_cases:
            with self.subTest(url=url, sha=sha, suite=suite, arch=arch):
                res = self._run(
                    (
                        str(self.tmp_dir / "out"),
                        arch,
                        "--sideload-kernel",
                        url,
                        "--sideload-kernel-sha256",
                        sha,
                        "--sideload-kernel-suite",
                        suite,
                    )
                )
                self.assertNotEqual(res.returncode, 0)

    def test_valid_default_build_and_dash_output_dir(self) -> None:
        res = self._run(("-dash-out", "x64"), cwd=self.tmp_dir)
        self.assertEqual(res.returncode, 0, res.stderr)
        out_dir = self.tmp_dir / "-dash-out"
        for name in ("vmlinuz", "initrd.img", "rootfs.qcow2"):
            self.assertEqual(
                (out_dir / name).read_text(encoding="utf-8"), f"fake-{name}"
            )
        call = json.loads(self.debos_log.read_text(encoding="utf-8"))
        self.assertIn("arch:amd64", call["argv"])
        self.assertFalse(any(a.startswith("kernel:") for a in call["argv"]))
        working_dir = pathlib.Path(call["cwd"])
        self.assertEqual(working_dir.parent, self.tmp_dir)
        self.assertIn(f"--artifactdir={working_dir}", call["argv"])
        self.assertFalse(working_dir.exists())
        self.assertEqual(
            {p.name for p in self.tmp_dir.iterdir() if p.is_dir()},
            {"bin", "-dash-out"},
        )

    def test_valid_sideload_build_default_suite(self) -> None:
        out_dir = self.tmp_dir / "x64-out"
        res = self._run(
            (
                str(out_dir),
                "x64",
                "--sideload-kernel",
                _AMD64_URL,
                "--sideload-kernel-sha256",
                _VALID_SHA256,
            )
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        call = json.loads(self.debos_log.read_text(encoding="utf-8"))
        self.assertIn("arch:amd64", call["argv"])
        self.assertIn(f"kernel:{_AMD64_URL}", call["argv"])
        self.assertIn(f"kernel_sha256:{_VALID_SHA256}", call["argv"])
        self.assertIn("kernel_suite:bookworm", call["argv"])

    def test_valid_sideload_build_lowercases_sha256(self) -> None:
        out_dir = self.tmp_dir / "arm-out"
        res = self._run(
            (
                str(out_dir),
                "arm64",
                "--sideload-kernel",
                _ARM64_URL,
                "--sideload-kernel-sha256",
                _VALID_SHA256.upper(),
                "--sideload-kernel-suite",
                "bookworm-backports",
            )
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        call = json.loads(self.debos_log.read_text(encoding="utf-8"))
        self.assertIn("arch:arm64", call["argv"])
        self.assertIn(f"kernel:{_ARM64_URL}", call["argv"])
        self.assertIn(f"kernel_sha256:{_VALID_SHA256}", call["argv"])
        self.assertIn("kernel_suite:bookworm-backports", call["argv"])

    def test_relative_tmpdir_normalizes_working_dir_and_cleans_up(
        self,
    ) -> None:
        rel_tmp = self.tmp_dir / "-rel-tmp"
        rel_tmp.mkdir()
        out_dir = self.tmp_dir / "out"
        res = self._run(
            (str(out_dir), "x64"),
            cwd=self.tmp_dir,
            tmpdir="-rel-tmp",
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        for name in ("vmlinuz", "initrd.img", "rootfs.qcow2"):
            self.assertEqual(
                (out_dir / name).read_text(encoding="utf-8"), f"fake-{name}"
            )
        call = json.loads(self.debos_log.read_text(encoding="utf-8"))
        artifact_args = [
            a for a in call["argv"] if a.startswith("--artifactdir=")
        ]
        self.assertEqual(len(artifact_args), 1)
        artifact_dir_str = artifact_args[0].removeprefix("--artifactdir=")
        self.assertTrue(artifact_dir_str.startswith("/"), artifact_dir_str)
        self.assertTrue(call["cwd"].startswith("/"), call["cwd"])
        working_dir = pathlib.Path(call["cwd"])
        self.assertEqual(pathlib.Path(artifact_dir_str), working_dir)
        self.assertEqual(working_dir.parent, rel_tmp)
        self.assertFalse(working_dir.exists())
        self.assertEqual(list(rel_tmp.iterdir()), [])


class BuildImageRootTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp_dir = pathlib.Path(
            self.enterContext(tempfile.TemporaryDirectory())
        ).resolve()
        self.fake_bin = self.tmp_dir / "bin"
        self.fake_bin.mkdir()
        self.debos_log = self.tmp_dir / "debos.json"
        for tool in ("zerofree", "qemu-img", "fstrim"):
            _write_executable(self.fake_bin / tool, "#!/bin/sh\nexit 0\n")
        _write_executable(
            self.fake_bin / "debos",
            f"""#!{sys.executable}
import json, pathlib, sys
pathlib.Path({str(self.debos_log)!r}).write_text(
    json.dumps(sys.argv[1:]), encoding="utf-8"
)
sys.exit(99)
""",
        )

    def test_rejects_root_execution(self) -> None:
        out_dir = self.tmp_dir / "out"
        cmd = [
            "bash",
            str(_SCRIPTS_DIR / "build-image.sh"),
            str(out_dir),
            "x64",
        ]
        if os.geteuid() != 0:
            unshare = shutil.which("unshare")
            if not unshare:
                self.skipTest("requires root or unshare -r")
            probe = subprocess.run(
                [unshare, "-r", "--", "true"],
                capture_output=True,
                text=True,
                check=False,
            )
            if probe.returncode != 0:
                self.skipTest(f"unshare -r unavailable: {probe.stderr.strip()}")
            cmd = [unshare, "-r", "--", *cmd]

        res = subprocess.run(
            cmd,
            cwd=str(self.tmp_dir),
            env=os.environ
            | {
                "PATH": f"{self.fake_bin}:{os.environ.get('PATH', '')}",
                "TMPDIR": str(self.tmp_dir),
            },
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("as root or under sudo", res.stderr)
        self.assertFalse(out_dir.exists())
        self.assertFalse(self.debos_log.exists())
        self.assertEqual(
            {p.name for p in self.tmp_dir.iterdir() if p.is_dir()},
            {"bin"},
        )


class SideloadKernelTest(unittest.TestCase):
    _use_real_gpgv: bool = False
    _signing_key: _SigningKey
    _other_key: _SigningKey

    @classmethod
    def setUpClass(cls) -> None:
        cls._use_real_gpgv = bool(
            shutil.which("gpgv") and shutil.which("openssl")
        )
        cls._signing_key = _SigningKey(cls._use_real_gpgv)
        cls._other_key = _SigningKey(cls._use_real_gpgv)

    def setUp(self) -> None:
        self.tmp_dir = pathlib.Path(
            self.enterContext(tempfile.TemporaryDirectory())
        ).resolve()
        self.fake_bin = self.tmp_dir / "bin"
        self.fake_bin.mkdir()
        self.fixtures_dir = self.tmp_dir / "fixtures"
        self.fixtures_dir.mkdir()
        self.url_map_path = self.tmp_dir / "url_map.json"
        self.wget_log = self.tmp_dir / "wget.json"
        self.apt_log = self.tmp_dir / "apt.json"
        self.keyring = self.tmp_dir / "debian-archive-keyring.gpg"
        self.keyring.write_bytes(self._signing_key.keyring_bytes)
        self.tmp_sources = self.tmp_dir / "sideload-kernel-snapshot.sources"
        self.sources_snapshot = self.tmp_dir / "sources_seen.txt"

        # Copy sideload_kernel.sh and redirect only the hardcoded root paths so
        # production code keeps no runtime override hooks.
        src_text = (_SCRIPTS_DIR / "debos" / "sideload_kernel.sh").read_text(
            encoding="utf-8"
        )
        old_keyring = 'keyring="/usr/share/keyrings/debian-archive-keyring.gpg"'
        old_sources = (
            'tmp_sources="/etc/apt/sources.list.d/'
            'sideload-kernel-snapshot.sources"'
        )
        self.assertEqual(src_text.count(old_keyring), 1)
        self.assertEqual(src_text.count(old_sources), 1)
        patched = src_text.replace(
            old_keyring, f'keyring="{self.keyring}"'
        ).replace(old_sources, f'tmp_sources="{self.tmp_sources}"')
        self.script = self.tmp_dir / "sideload_kernel.sh"
        _write_executable(self.script, patched)

        _write_executable(self.fake_bin / "dpkg", "#!/bin/sh\necho amd64\n")
        _write_executable(
            self.fake_bin / "wget",
            f"""#!{sys.executable}
import json, pathlib, shutil, sys
args = sys.argv[1:]
log_path = pathlib.Path({str(self.wget_log)!r})
calls = json.loads(log_path.read_text("utf-8")) if log_path.exists() else []
calls.append(args)
log_path.write_text(json.dumps(calls), "utf-8")
if "--https-only" not in args or "-nv" not in args:
    sys.stderr.write(f"wget missing expected flags: {{args}}\\n")
    sys.exit(2)
out_idx = args.index("-O")
dest = args[out_idx + 1]
url = args[-1]
url_map = json.loads(pathlib.Path({str(self.url_map_path)!r}).read_text("utf-8"))
if url not in url_map:
    sys.stderr.write(f"404 Not Found: {{url}}\\n")
    sys.exit(8)
shutil.copyfile(url_map[url], dest)
""",
        )
        _write_executable(
            self.fake_bin / "apt-get",
            f"""#!{sys.executable}
import json, pathlib, sys
log_path = pathlib.Path({str(self.apt_log)!r})
calls = json.loads(log_path.read_text("utf-8")) if log_path.exists() else []
calls.append(sys.argv[1:])
log_path.write_text(json.dumps(calls), "utf-8")
src = pathlib.Path({str(self.tmp_sources)!r})
if sys.argv[1:2] == ["update"] and src.exists():
    pathlib.Path({str(self.sources_snapshot)!r}).write_text(
        src.read_text("utf-8"), "utf-8"
    )
""",
        )
        if not self._use_real_gpgv:
            _write_executable(
                self.fake_bin / "gpgv",
                f"""#!{sys.executable}
import hashlib, hmac, pathlib, sys
args = sys.argv[1:]
if len(args) != 4 or args[0] != "--keyring":
    sys.exit(2)
key = pathlib.Path(args[1]).read_bytes()
sig = pathlib.Path(args[2]).read_bytes()
data = pathlib.Path(args[3]).read_bytes()
expected = hmac.new(key, data, hashlib.sha256).digest()
sys.exit(0 if hmac.compare_digest(sig, expected) else 1)
""",
            )
        if not shutil.which("xz"):
            _write_executable(
                self.fake_bin / "xz",
                f"""#!{sys.executable}
import lzma, pathlib, sys
sys.stdout.buffer.write(lzma.decompress(pathlib.Path(sys.argv[-1]).read_bytes()))
""",
            )

    def _prepare_archive(
        self,
        *,
        suite: str = "bookworm",
        release_suite_header: str | None = None,
        release_codename_header: str | None = None,
        deb_bytes: bytes = b"synthetic-kernel-deb-payload",
        packages_sha256_override: str | None = None,
        release_pkg_sha256_override: str | None = None,
        include_pkg_in_release: bool = True,
        include_deb_in_packages: bool = True,
        trailing_blank_line: bool = True,
        signer: _SigningKey | None = None,
        tamper_release_after_sign: bool = False,
        omit_release_sig: bool = False,
    ) -> str:
        deb_sha = hashlib.sha256(deb_bytes).hexdigest()
        index_sha = packages_sha256_override or deb_sha
        stanzas = [
            "Package: other-pkg\n"
            "Filename: pool/main/o/other/other_1.0_amd64.deb\n"
            f"SHA256: {'0' * 64}\n",
        ]
        if include_deb_in_packages:
            stanzas.append(
                "Package: linux-image-6.1.123-amd64\n"
                f"Filename: {_AMD64_POOL_REL}\n"
                f"SHA256: {index_sha}\n"
            )
        packages_text = "\n".join(stanzas) + (
            "\n" if trailing_blank_line else ""
        )
        packages_xz = lzma.compress(packages_text.encode("utf-8"))
        pkg_xz_sha = (
            release_pkg_sha256_override
            or hashlib.sha256(packages_xz).hexdigest()
        )

        hdr_suite = release_suite_header or suite
        hdr_codename = release_codename_header or hdr_suite
        release_lines = [
            "Origin: Debian",
            f"Suite: {hdr_suite}",
            f"Codename: {hdr_codename}",
        ]
        if suite.endswith("-backports"):
            release_lines.extend(
                [
                    "NotAutomatic: yes",
                    "ButAutomaticUpgrades: yes",
                ]
            )
        release_lines.extend(
            [
                "MD5Sum:",
                f" {'f' * 32} 10 main/binary-amd64/Packages.xz",
                "SHA256:",
                f" {'1' * 64} 10 main/binary-arm64/Packages.xz",
            ]
        )
        if include_pkg_in_release:
            release_lines.append(
                f" {pkg_xz_sha} {len(packages_xz)} main/binary-amd64/Packages.xz"
            )
        release_lines.append("Acquire-By-Hash: yes")
        release_bytes = ("\n".join(release_lines) + "\n").encode("utf-8")

        key = signer or self._signing_key
        sig_bytes = key.sign(release_bytes)
        if tamper_release_after_sign:
            release_bytes += b"# tampered\n"

        rel_file = self.fixtures_dir / "Release"
        sig_file = self.fixtures_dir / "Release.gpg"
        pkg_file = self.fixtures_dir / "Packages.xz"
        deb_file = self.fixtures_dir / "kernel.deb"
        rel_file.write_bytes(release_bytes)
        sig_file.write_bytes(sig_bytes)
        pkg_file.write_bytes(packages_xz)
        deb_file.write_bytes(deb_bytes)

        url_map = {
            f"{_SNAPSHOT_BASE}/dists/{suite}/Release": str(rel_file),
            f"{_SNAPSHOT_BASE}/dists/{suite}/main/binary-amd64/Packages.xz": str(
                pkg_file
            ),
            _AMD64_URL: str(deb_file),
        }
        if not omit_release_sig:
            url_map[f"{_SNAPSHOT_BASE}/dists/{suite}/Release.gpg"] = str(
                sig_file
            )
        self.url_map_path.write_text(json.dumps(url_map), encoding="utf-8")
        return deb_sha

    def _run(
        self,
        args: collections.abc.Sequence[str],
        *,
        cwd: pathlib.Path | None = None,
        tmpdir: str | None = None,
    ) -> subprocess.CompletedProcess[str]:
        env = os.environ | {
            "PATH": f"{self.fake_bin}:{os.environ.get('PATH', '')}",
            "TMPDIR": str(self.tmp_dir) if tmpdir is None else tmpdir,
        }
        return subprocess.run(
            ["sh", str(self.script), *args],
            cwd=str(cwd) if cwd is not None else None,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )

    def _wget_urls(self) -> list[str]:
        if not self.wget_log.exists():
            return []
        calls: list[list[str]] = json.loads(
            self.wget_log.read_text(encoding="utf-8")
        )
        return [call[-1] for call in calls]

    def test_valid_signed_install_and_cleanup(self) -> None:
        deb_sha = self._prepare_archive(suite="bookworm-backports")
        res = self._run((_AMD64_URL, deb_sha.upper(), "bookworm-backports"))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(
            self._wget_urls(),
            [
                f"{_SNAPSHOT_BASE}/dists/bookworm-backports/Release",
                f"{_SNAPSHOT_BASE}/dists/bookworm-backports/Release.gpg",
                f"{_SNAPSHOT_BASE}/dists/bookworm-backports/main/binary-amd64/Packages.xz",
                _AMD64_URL,
            ],
        )
        apt_calls = json.loads(self.apt_log.read_text(encoding="utf-8"))
        self.assertEqual(len(apt_calls), 2)
        self.assertEqual(apt_calls[0], ["update", "-o", "Acquire::Retries=3"])
        self.assertEqual(
            apt_calls[1][:-1],
            [
                "install",
                "-y",
                "--no-install-recommends",
                "-t",
                "bookworm-backports",
                "-o",
                "Acquire::Retries=3",
            ],
        )
        deb_arg = pathlib.Path(apt_calls[1][-1])
        self.assertEqual(deb_arg.name, "sideloaded-kernel.deb")
        self.assertEqual(deb_arg.parent.parent, self.tmp_dir)
        self.assertFalse(deb_arg.parent.exists())
        sources = self.sources_snapshot.read_text(encoding="utf-8")
        self.assertIn(f"URIs: {_SNAPSHOT_BASE}", sources)
        self.assertIn("Suites: bookworm-backports", sources)
        self.assertIn(f"Signed-By: {self.keyring}", sources)
        self.assertIn("Check-Valid-Until: no", sources)
        self.assertFalse(self.tmp_sources.exists())
        self.assertEqual(
            {p.name for p in self.tmp_dir.iterdir() if p.is_dir()},
            {"bin", "fixtures"},
        )

    def test_valid_default_suite_and_no_trailing_blank_line(self) -> None:
        deb_sha = self._prepare_archive(
            suite="bookworm", trailing_blank_line=False
        )
        res = self._run((_AMD64_URL, deb_sha))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(
            self._wget_urls(),
            [
                f"{_SNAPSHOT_BASE}/dists/bookworm/Release",
                f"{_SNAPSHOT_BASE}/dists/bookworm/Release.gpg",
                f"{_SNAPSHOT_BASE}/dists/bookworm/main/binary-amd64/Packages.xz",
                _AMD64_URL,
            ],
        )
        apt_calls = json.loads(self.apt_log.read_text(encoding="utf-8"))
        self.assertEqual(len(apt_calls), 2)
        self.assertEqual(
            apt_calls[1][:-1],
            [
                "install",
                "-y",
                "--no-install-recommends",
                "-t",
                "bookworm",
                "-o",
                "Acquire::Retries=3",
            ],
        )

    def test_valid_sid_suite(self) -> None:
        deb_sha = self._prepare_archive(
            suite="sid",
            release_suite_header="unstable",
            release_codename_header="sid",
        )
        res = self._run((_AMD64_URL, deb_sha, "sid"))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(
            self._wget_urls(),
            [
                f"{_SNAPSHOT_BASE}/dists/sid/Release",
                f"{_SNAPSHOT_BASE}/dists/sid/Release.gpg",
                f"{_SNAPSHOT_BASE}/dists/sid/main/binary-amd64/Packages.xz",
                _AMD64_URL,
            ],
        )
        apt_calls = json.loads(self.apt_log.read_text(encoding="utf-8"))
        self.assertEqual(len(apt_calls), 2)
        self.assertEqual(
            apt_calls[1][:-1],
            [
                "install",
                "-y",
                "--no-install-recommends",
                "-t",
                "sid",
                "-o",
                "Acquire::Retries=3",
            ],
        )
        sources = self.sources_snapshot.read_text(encoding="utf-8")
        self.assertIn("Suites: sid", sources)

    def test_relative_tmpdir_normalizes_deb_path_and_cleans_up(self) -> None:
        deb_sha = self._prepare_archive(suite="bookworm")
        rel_tmp = self.tmp_dir / "rel_tmp"
        rel_tmp.mkdir()
        res = self._run(
            (_AMD64_URL, deb_sha),
            cwd=self.tmp_dir,
            tmpdir="rel_tmp",
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        apt_calls = json.loads(self.apt_log.read_text(encoding="utf-8"))
        self.assertEqual(len(apt_calls), 2)
        self.assertEqual(apt_calls[1][0], "install")
        deb_arg_str = apt_calls[1][-1]
        self.assertTrue(deb_arg_str.startswith("/"), deb_arg_str)
        deb_arg = pathlib.Path(deb_arg_str)
        self.assertEqual(deb_arg.name, "sideloaded-kernel.deb")
        self.assertEqual(deb_arg.parent.parent, rel_tmp)
        self.assertFalse(deb_arg.parent.exists())
        self.assertEqual(list(rel_tmp.iterdir()), [])
        self.assertFalse(self.tmp_sources.exists())

    def test_rejects_bad_arguments(self) -> None:
        cases = (
            (_AMD64_URL,),
            (_AMD64_URL, _VALID_SHA256, "bookworm", "extra"),
            (f"https://example.com/{_AMD64_POOL_REL}", _VALID_SHA256),
            (_AMD64_URL.replace("6.1.123", "6.1..123"), _VALID_SHA256),
            (_AMD64_URL + "\n", _VALID_SHA256),
            (_AMD64_URL, _VALID_SHA256 + "\n"),
            (_AMD64_URL, _VALID_SHA256, "bookworm\n"),
            (_AMD64_URL, _VALID_SHA256, "bookworm\r"),
            (_AMD64_URL, "bad"),
            (_AMD64_URL, _VALID_SHA256, ""),
            (_AMD64_URL, _VALID_SHA256, "BAD"),
            (_ARM64_URL, _VALID_SHA256),
        )
        for args in cases:
            with self.subTest(args=args):
                res = self._run(args)
                self.assertNotEqual(res.returncode, 0)
        self.assertFalse(self.wget_log.exists())

    def test_rejects_tampered_release_signature(self) -> None:
        deb_sha = self._prepare_archive(tamper_release_after_sign=True)
        res = self._run((_AMD64_URL, deb_sha))
        self.assertNotEqual(res.returncode, 0)
        urls = self._wget_urls()
        self.assertIn(f"{_SNAPSHOT_BASE}/dists/bookworm/Release", urls)
        self.assertNotIn(_AMD64_URL, urls)
        self.assertFalse(self.apt_log.exists())

    def test_rejects_untrusted_signing_key(self) -> None:
        deb_sha = self._prepare_archive(signer=self._other_key)
        res = self._run((_AMD64_URL, deb_sha))
        self.assertNotEqual(res.returncode, 0)
        urls = self._wget_urls()
        self.assertIn(f"{_SNAPSHOT_BASE}/dists/bookworm/Release", urls)
        self.assertNotIn(_AMD64_URL, urls)
        self.assertFalse(self.apt_log.exists())

    def test_rejects_missing_release_signature(self) -> None:
        deb_sha = self._prepare_archive(omit_release_sig=True)
        res = self._run((_AMD64_URL, deb_sha))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("404 Not Found", res.stderr)
        urls = self._wget_urls()
        self.assertIn(f"{_SNAPSHOT_BASE}/dists/bookworm/Release.gpg", urls)
        self.assertNotIn(_AMD64_URL, urls)
        self.assertFalse(self.apt_log.exists())

    def test_rejects_suite_mismatch(self) -> None:
        deb_sha = self._prepare_archive(
            suite="bookworm", release_suite_header="sid"
        )
        res = self._run((_AMD64_URL, deb_sha, "bookworm"))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("does not match expected suite", res.stderr)
        urls = self._wget_urls()
        self.assertIn(f"{_SNAPSHOT_BASE}/dists/bookworm/Release", urls)
        self.assertNotIn(_AMD64_URL, urls)
        self.assertFalse(self.apt_log.exists())

    def test_rejects_missing_packages_entry_in_release(self) -> None:
        deb_sha = self._prepare_archive(include_pkg_in_release=False)
        res = self._run((_AMD64_URL, deb_sha))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("Could not find valid SHA-256", res.stderr)
        urls = self._wget_urls()
        self.assertIn(f"{_SNAPSHOT_BASE}/dists/bookworm/Release", urls)
        self.assertNotIn(_AMD64_URL, urls)
        self.assertFalse(self.apt_log.exists())

    def test_rejects_packages_xz_sha256_mismatch(self) -> None:
        deb_sha = self._prepare_archive(release_pkg_sha256_override="b" * 64)
        res = self._run((_AMD64_URL, deb_sha))
        self.assertNotEqual(res.returncode, 0)
        urls = self._wget_urls()
        self.assertIn(
            f"{_SNAPSHOT_BASE}/dists/bookworm/main/binary-amd64/Packages.xz",
            urls,
        )
        self.assertNotIn(_AMD64_URL, urls)
        self.assertFalse(self.apt_log.exists())

    def test_rejects_deb_missing_from_packages(self) -> None:
        deb_sha = self._prepare_archive(include_deb_in_packages=False)
        res = self._run((_AMD64_URL, deb_sha))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("not found in signed", res.stderr)
        urls = self._wget_urls()
        self.assertIn(
            f"{_SNAPSHOT_BASE}/dists/bookworm/main/binary-amd64/Packages.xz",
            urls,
        )
        self.assertNotIn(_AMD64_URL, urls)
        self.assertFalse(self.apt_log.exists())

    def test_rejects_caller_sha256_mismatch_against_archive(self) -> None:
        deb_sha = self._prepare_archive(packages_sha256_override="c" * 64)
        res = self._run((_AMD64_URL, deb_sha))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("does not match signed Debian archive", res.stderr)
        urls = self._wget_urls()
        self.assertIn(
            f"{_SNAPSHOT_BASE}/dists/bookworm/main/binary-amd64/Packages.xz",
            urls,
        )
        self.assertNotIn(_AMD64_URL, urls)
        self.assertFalse(self.apt_log.exists())

    def test_rejects_downloaded_deb_sha256_mismatch(self) -> None:
        deb_sha = self._prepare_archive()
        (self.fixtures_dir / "kernel.deb").write_bytes(b"corrupted-deb-bytes")
        res = self._run((_AMD64_URL, deb_sha))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn(_AMD64_URL, self._wget_urls())
        self.assertFalse(self.apt_log.exists())
        self.assertFalse(self.tmp_sources.exists())
        self.assertEqual(
            {p.name for p in self.tmp_dir.iterdir() if p.is_dir()},
            {"bin", "fixtures"},
        )


def main() -> None:
    global _SCRIPTS_DIR
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--scripts-dir", default="")
    args, remaining = parser.parse_known_args()
    if args.scripts_dir:
        _SCRIPTS_DIR = pathlib.Path(args.scripts_dir).resolve()
    unittest.main(argv=[sys.argv[0]] + remaining)


if __name__ == "__main__":
    main()
