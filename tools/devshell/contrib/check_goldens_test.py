# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import importlib.util
import io
import json
import os
import pathlib
import subprocess
import tempfile
import types
import unittest
from collections.abc import Mapping, Sequence
from typing import Any
from unittest import mock


def _load_check_goldens() -> types.ModuleType:
    script_path = pathlib.Path(__file__).resolve().parent / "check-goldens.py"
    spec = importlib.util.spec_from_file_location("check_goldens", script_path)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


_check_goldens = _load_check_goldens()


def _make_rule(
    name: str,
    rule_class: str,
    attrs: Mapping[str, Mapping[str, Any]],
    rule_inputs: Sequence[str] = (),
) -> Mapping[str, Any]:
    return {
        "name": name,
        "ruleClass": rule_class,
        "attribute": tuple({"name": k} | dict(v) for k, v in attrs.items()),
        "ruleInput": tuple(rule_inputs),
    }


def _write_json(path: pathlib.Path, data: Any):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data))


def _create_bazel_pkg(
    root: pathlib.Path, rel_dir: str, filename: str = "BUILD.bazel"
):
    pkg_dir = root / rel_dir
    pkg_dir.mkdir(parents=True, exist_ok=True)
    (pkg_dir / filename).write_text("")


def _setup_workspace(
    tmpdir: str,
    *,
    gn_entries: Sequence[Mapping[str, Any]] = (),
    gn_args: Mapping[str, Any] | None = None,
    rbe_settings: Mapping[str, Any] | None = None,
) -> tuple[pathlib.Path, pathlib.Path]:
    root = pathlib.Path(tmpdir)
    _create_bazel_pkg(root, "tools/fidl/gidl")
    build_dir = root / "out" / "default"
    _write_json(build_dir / "golden_files.json", list(gn_entries))
    _write_json(
        build_dir / "args.json",
        dict(gn_args) if gn_args is not None else {},
    )
    if rbe_settings is not None:
        _write_json(build_dir / "rbe_settings.json", rbe_settings)
    return (root, build_dir)


class TestLabelAndPathHelpers(unittest.TestCase):
    def test_normalize_bazel_label(self):
        self.assertEqual(
            _check_goldens._normalize_bazel_label("@@//tools/fidl/gidl:foo"),
            "//tools/fidl/gidl:foo",
        )
        self.assertEqual(
            _check_goldens._normalize_bazel_label("@//tools/fidl/gidl:foo"),
            "//tools/fidl/gidl:foo",
        )
        self.assertEqual(
            _check_goldens._normalize_bazel_label("//tools/fidl/gidl:foo"),
            "//tools/fidl/gidl:foo",
        )
        self.assertEqual(
            _check_goldens._normalize_bazel_label("@platforms//os:linux"),
            "@platforms//os:linux",
        )

    def test_bazel_label_to_source_path(self):
        self.assertEqual(
            _check_goldens._bazel_label_to_source_path(
                "//tools/fidl/gidl:goldens/cpp.golden"
            ),
            "tools/fidl/gidl/goldens/cpp.golden",
        )
        self.assertEqual(
            _check_goldens._bazel_label_to_source_path("@@//:top.golden"),
            "top.golden",
        )
        self.assertEqual(
            _check_goldens._bazel_label_to_source_path("//sdk/foo"),
            "sdk/foo/foo",
        )
        self.assertIsNone(
            _check_goldens._bazel_label_to_source_path("@external//pkg:file")
        )
        self.assertIsNone(_check_goldens._bazel_label_to_source_path("//:"))

    def test_quote_bazel_query_label(self):
        self.assertEqual(
            _check_goldens._quote_bazel_query_label("//foo:c++_test"),
            '"//foo:c++_test"',
        )
        self.assertEqual(
            _check_goldens._quote_bazel_query_label('//foo:bar"baz'),
            '"//foo:bar\\"baz"',
        )


class TestSourceRootDiscoveryAndQuery(unittest.TestCase):
    def test_discover_bazel_source_roots_filters_and_sorts(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            root = pathlib.Path(tmpdir)
            # Clean directories containing nested BUILD.bazel or BUILD files.
            _create_bazel_pkg(root, "tools/fidl/gidl", "BUILD.bazel")
            _create_bazel_pkg(root, "docs/reference/fidl", "BUILD")
            _create_bazel_pkg(root, "build/bazel/rules", "BUILD.bazel")
            # Directory without any BUILD / BUILD.bazel files -> ignored.
            (root / "empty_dir" / "nested").mkdir(parents=True)
            (root / "empty_dir" / "nested" / "README.md").write_text("")
            # Hidden directory inside a non-Bazel dir -> ignored.
            _create_bazel_pkg(root, "only_hidden/.hidden", "BUILD.bazel")
            # Excluded top-level directories -> ignored even with BUILD.bazel.
            for excluded in (
                ".git",
                ".fx",
                "out",
                "bazel-bin",
                "bazel-out",
                "fuchsia_build_generated",
                "prebuilt",
                "third_party",
                "vendor",
            ):
                _create_bazel_pkg(root, f"{excluded}/sub", "BUILD.bazel")
            # Top-level symlink to a directory -> ignored.
            (root / "symlink_dir").symlink_to(root / "tools")
            # Top-level file -> ignored.
            (root / "BUILD.bazel").write_text("")

            discovered = _check_goldens._discover_bazel_source_roots(
                tmpdir, str(root / "out" / "default")
            )

        self.assertSequenceEqual(discovered, ("build", "docs", "tools"))

    def test_discover_excludes_custom_build_dir_and_bazelignore(self):
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            tempfile.TemporaryDirectory() as external_build_dir,
        ):
            root = pathlib.Path(tmpdir)
            _create_bazel_pkg(root, "tools/fidl/gidl")
            # Custom build directory under FUCHSIA_DIR containing generated BUILD.bazel.
            _create_bazel_pkg(root, "out-x64/gen/build/bazel/workspace")
            # Directories referenced by .bazelignore.
            _create_bazel_pkg(root, "ignored_top/pkg")
            _create_bazel_pkg(root, "only_ignored_sub/generated")
            _create_bazel_pkg(root, "partial_root/ignored_sub")
            _create_bazel_pkg(root, "partial_root/real_pkg")
            (root / ".bazelignore").write_text(
                "\n".join(
                    (
                        "# Comment line",
                        "",
                        "ignored_top/",
                        "/only_ignored_sub/generated/",
                        "partial_root/ignored_sub",
                    )
                )
                + "\n"
            )

            discovered_custom = _check_goldens._discover_bazel_source_roots(
                tmpdir, str(root / "out-x64")
            )
            self.assertSequenceEqual(
                discovered_custom, ("partial_root", "tools")
            )

            # Edge cases: build_dir == fuchsia_dir and build_dir outside fuchsia_dir.
            discovered_same = _check_goldens._discover_bazel_source_roots(
                tmpdir, tmpdir
            )
            self.assertSequenceEqual(
                discovered_same, ("out-x64", "partial_root", "tools")
            )
            discovered_external = _check_goldens._discover_bazel_source_roots(
                tmpdir, external_build_dir
            )
            self.assertSequenceEqual(
                discovered_external, ("out-x64", "partial_root", "tools")
            )

    def test_build_bazel_golden_query_with_roots_and_suites(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            root = pathlib.Path(tmpdir)
            _create_bazel_pkg(root, "build/rules")
            _create_bazel_pkg(root, "tools/fidl")
            _create_bazel_pkg(root, "vendor/acme")
            _create_bazel_pkg(root, "custom-out/gen")

            query = _check_goldens._build_bazel_golden_query(
                tmpdir,
                str(root / "custom-out"),
                ("//vendor/acme:c++_tests", "//tools/fidl:tests"),
            )

        self.assertIsNotNone(query)
        assert query is not None
        self.assertIn("//build/... + //tools/... - //build/bazel/...", query)
        self.assertNotIn("//vendor/...", query)
        self.assertNotIn("//custom-out/...", query)
        self.assertIn(
            'attr(tags, "[\\[ ]golden_test[,\\]]", $non_manual)', query
        )
        self.assertIn("verify_golden_files", query)
        self.assertIn("_golden_go_proto", query)
        self.assertIn("_verify_rustc_bindgen_golden", query)
        self.assertIn("devicetree", query)
        self.assertIn(
            'deps(kind("^_dml_parsed_check rule$", $non_manual), 1)',
            query,
        )
        self.assertIn(
            'tests(set("//vendor/acme:c++_tests" "//tools/fidl:tests"))',
            query,
        )

    def test_build_bazel_golden_query_empty_returns_none(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            self.assertIsNone(
                _check_goldens._build_bazel_golden_query(
                    tmpdir, os.path.join(tmpdir, "out"), ()
                )
            )


class TestRbeSettings(unittest.TestCase):
    def test_rbe_args_remote_nocache_local_disabled_and_missing(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            # Missing rbe_settings.json -> empty tuples.
            self.assertSequenceEqual(
                _check_goldens._bazel_rbe_config_args(tmpdir), ()
            )
            self.assertSequenceEqual(
                _check_goldens._bazel_rbe_analysis_config_args(tmpdir), ()
            )

            settings_path = pathlib.Path(tmpdir) / "rbe_settings.json"
            cases = (
                (
                    {"bazel_enable": True, "bazel_exec_strategy": "remote"},
                    ("--config=remote",),
                    ("--config=_remote_analysis",),
                ),
                (
                    {"bazel_enable": True, "bazel_exec_strategy": "nocache"},
                    ("--config=nocache",),
                    ("--config=_remote_analysis",),
                ),
                (
                    {"bazel_enable": True, "bazel_exec_strategy": "local"},
                    ("--config=remote_cache_only",),
                    (),
                ),
                (
                    {"bazel_enable": False, "bazel_exec_strategy": "remote"},
                    (),
                    (),
                ),
            )
            for final_cfg, expected_exec, expected_analysis in cases:
                _write_json(settings_path, {"final": final_cfg})
                self.assertSequenceEqual(
                    _check_goldens._bazel_rbe_config_args(tmpdir),
                    expected_exec,
                )
                self.assertSequenceEqual(
                    _check_goldens._bazel_rbe_analysis_config_args(tmpdir),
                    expected_analysis,
                )

    def test_malformed_rbe_settings_propagates_error(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            (pathlib.Path(tmpdir) / "rbe_settings.json").write_text("{bad json")
            with self.assertRaises(json.JSONDecodeError):
                _check_goldens._bazel_rbe_config_args(tmpdir)
            with self.assertRaises(json.JSONDecodeError):
                _check_goldens._bazel_rbe_analysis_config_args(tmpdir)


class TestRuleParsing(unittest.TestCase):
    def test_parse_golden_test(self):
        rule = _make_rule(
            "//tools/fidl/fidlc:fidlc_golden_tests",
            "host_test",
            {
                "tags": {"stringListValue": ["golden_test"]},
                "target_compatible_with": {
                    "stringListValue": ["@platforms//os:linux"]
                },
                "test_args": {
                    "stringListValue": [
                        "--label=//tools/fidl/fidlc:fidlc_golden_tests",
                        "--golden-source-path=tools/fidl/fidlc/goldens/bits.json.golden",
                        "--golden-source-path=tools/fidl/fidlc/goldens/enum.json.golden",
                    ]
                },
            },
        )
        parsed = _check_goldens._parse_bazel_golden_rule(rule)
        self.assertIsNotNone(parsed)
        assert parsed is not None
        self.assertTrue(parsed.is_golden_test)
        self.assertFalse(parsed.has_configurable_goldens)
        self.assertSequenceEqual(
            parsed.goldens,
            (
                "tools/fidl/fidlc/goldens/bits.json.golden",
                "tools/fidl/fidlc/goldens/enum.json.golden",
            ),
        )

    def test_parse_static_build_action_rules(self):
        verify_rule = _make_rule(
            "//tools/fidl/gidl:gidl_golden_tests",
            "verify_golden_files",
            {
                "golden_files": {
                    "stringListValue": [
                        "//tools/fidl/gidl:goldens/cpp_golden.cc.golden",
                        "//tools/fidl/gidl:goldens/rust_golden.rs.golden",
                    ]
                },
                "target_compatible_with": {
                    "stringListValue": ["@platforms//os:linux"]
                },
            },
        )
        parsed_verify = _check_goldens._parse_bazel_golden_rule(verify_rule)
        assert parsed_verify is not None
        self.assertFalse(parsed_verify.is_golden_test)
        self.assertFalse(parsed_verify.has_configurable_goldens)
        self.assertSequenceEqual(
            parsed_verify.goldens,
            (
                "tools/fidl/gidl/goldens/cpp_golden.cc.golden",
                "tools/fidl/gidl/goldens/rust_golden.rs.golden",
            ),
        )

        proto_rule = _make_rule(
            "//tools/virtual_device:proto",
            "_golden_go_proto",
            {
                "goldens": {
                    "stringListValue": [
                        "//tools/virtual_device:virtual_device.pb.go"
                    ]
                },
                "descriptor_golden": {
                    "stringValue": "//tools/virtual_device:virtual_device.desc.pb"
                },
            },
        )
        parsed_proto = _check_goldens._parse_bazel_golden_rule(proto_rule)
        assert parsed_proto is not None
        self.assertSequenceEqual(
            parsed_proto.goldens,
            (
                "tools/virtual_device/virtual_device.desc.pb",
                "tools/virtual_device/virtual_device.pb.go",
            ),
        )

        bindgen_rule = _make_rule(
            "//sdk/lib/async/rust/sys:bindgen_golden",
            "_verify_rustc_bindgen_golden",
            {
                "checked_in_source": {
                    "stringValue": "//sdk/lib/async/rust/sys:src/bindings.rs"
                }
            },
        )
        parsed_bindgen = _check_goldens._parse_bazel_golden_rule(bindgen_rule)
        assert parsed_bindgen is not None
        self.assertSequenceEqual(
            parsed_bindgen.goldens, ("sdk/lib/async/rust/sys/src/bindings.rs",)
        )

        dts_rule = _make_rule(
            "//src/devices/board/drivers/vim3:vim3_dtb",
            "devicetree",
            {
                "golden": {
                    "stringValue": "//src/devices/board/drivers/vim3:vim3.dts"
                }
            },
        )
        parsed_dts = _check_goldens._parse_bazel_golden_rule(dts_rule)
        assert parsed_dts is not None
        self.assertSequenceEqual(
            parsed_dts.goldens, ("src/devices/board/drivers/vim3/vim3.dts",)
        )

    def test_parse_single_select_always_marks_configurable(self):
        # Even a single-valued select() with only one main-repo golden branch
        # (e.g. `{"//src/cond:x": "//pkg:a.golden", "//conditions:default": None}`)
        # must mark has_configurable_goldens=True so cquery resolves whether the
        # None branch is active. Non-golden attrs (including $config_dependencies
        # outside //build/, $verify_script, candidate_files, srcs, dts, deps)
        # must be excluded without dropping goldens under //build/.
        single_with_none = _make_rule(
            "//build/tools/foo:bar",
            "verify_golden_files",
            {
                "golden_file": {"type": "LABEL", "explicitlySpecified": True},
                "$config_dependencies": {
                    "type": "LABEL_LIST",
                    "stringListValue": ["//src/cond:x"],
                },
                "$verify_script": {
                    "type": "LABEL",
                    "stringValue": "//build/testing:verify_golden_files",
                },
                "candidate_files": {
                    "type": "LABEL_LIST",
                    "stringListValue": ["//build/tools/foo:generated"],
                },
                "package_metadata": {
                    "type": "LABEL_LIST",
                    "stringListValue": ["//:license"],
                },
            },
            rule_inputs=(
                "//:license",
                "//src/cond:x",
                "//build/testing:verify_golden_files",
                "//build/tools/foo:generated",
                "//build/tools/foo:expected.golden",
            ),
        )
        parsed_build_golden = _check_goldens._parse_bazel_golden_rule(
            single_with_none
        )
        assert parsed_build_golden is not None
        self.assertTrue(parsed_build_golden.has_configurable_goldens)
        self.assertSequenceEqual(
            parsed_build_golden.goldens, ("build/tools/foo/expected.golden",)
        )

        # Non-golden inputs on other rule classes (e.g. devicetree dts/deps)
        # and config_settings outside //build/ do not leak into candidates.
        dts_select = _make_rule(
            "//boards/foo:dtb",
            "devicetree",
            {
                "golden": {"type": "LABEL", "explicitlySpecified": True},
                "dts": {"type": "LABEL", "stringValue": "//boards/foo:foo.dts"},
                "deps": {
                    "type": "LABEL_LIST",
                    "stringListValue": ["//boards/foo:inc"],
                },
                "$config_dependencies": {
                    "type": "LABEL_LIST",
                    "stringListValue": ["//boards/foo:is_special"],
                },
            },
            rule_inputs=(
                "//boards/foo:foo.dts",
                "//boards/foo:inc",
                "//boards/foo:is_special",
                "//boards/foo:foo.golden.dts",
            ),
        )
        parsed_dts_select = _check_goldens._parse_bazel_golden_rule(dts_select)
        assert parsed_dts_select is not None
        self.assertTrue(parsed_dts_select.has_configurable_goldens)
        self.assertSequenceEqual(
            parsed_dts_select.goldens, ("boards/foo/foo.golden.dts",)
        )

    def test_parse_sdk_history_select_defers_to_cquery(self):
        # API-level selects (like verify_public_symbols) always mark
        # has_configurable_goldens=True and keep all branch goldens as prefilter
        # candidates instead of statically guessing from GN args.json.
        rule = _make_rule(
            "//sdk/lib/fdio:fdio.verify_public_symbols",
            "verify_golden_files",
            {
                "golden_file": {"type": "LABEL", "explicitlySpecified": True},
                "$config_dependencies": {
                    "type": "LABEL_LIST",
                    "stringListValue": [
                        "//build/bazel/versioning:is_api_level_NEXT",
                        "//build/bazel/versioning:is_api_level_PLATFORM",
                    ],
                },
                "$verify_script": {
                    "type": "LABEL",
                    "stringValue": "//build/testing:verify_golden_files",
                },
                "candidate_files": {
                    "type": "LABEL_LIST",
                    "stringListValue": ["//sdk/lib/fdio:current.ifs"],
                },
            },
            rule_inputs=(
                "//build/bazel/versioning:is_api_level_NEXT",
                "//build/bazel/versioning:is_api_level_PLATFORM",
                "//build/testing:verify_golden_files",
                "//sdk/lib/fdio:current.ifs",
                "//sdk/lib/fdio:libfdio.ifs",
                "//sdk/history/NEXT:libfdio.ifs",
            ),
        )
        parsed = _check_goldens._parse_bazel_golden_rule(rule)
        assert parsed is not None
        self.assertTrue(parsed.has_configurable_goldens)
        self.assertSequenceEqual(
            parsed.goldens,
            ("sdk/lib/fdio/libfdio.ifs", "sdk/history/NEXT/libfdio.ifs"),
        )

    def test_parse_list_select_always_marks_configurable(self):
        # Even when ruleInput yields non-empty paths (from all branches), a
        # list attribute using select() must mark has_configurable_goldens=True
        # so cquery resolves the real active-branch list.
        rule = _make_rule(
            "//tools/fidl/custom:multi_branch",
            "verify_golden_files",
            {
                "golden_files": {
                    "type": "LABEL_LIST",
                    "explicitlySpecified": True,
                },
                "candidate_files": {
                    "type": "LABEL_LIST",
                    "stringListValue": ["//tools/fidl/custom:out"],
                },
            },
            rule_inputs=(
                "//tools/fidl/custom:out",
                "//tools/fidl/custom:common.golden",
                "//tools/fidl/custom:x64.golden",
                "//tools/fidl/custom:arm64.golden",
            ),
        )
        parsed = _check_goldens._parse_bazel_golden_rule(rule)
        assert parsed is not None
        self.assertTrue(parsed.has_configurable_goldens)
        self.assertSequenceEqual(
            parsed.goldens,
            (
                "tools/fidl/custom/common.golden",
                "tools/fidl/custom/x64.golden",
                "tools/fidl/custom/arm64.golden",
            ),
        )

    def test_parse_build_action_rule_with_golden_test_tag(self):
        rule = _make_rule(
            "//tools/fidl/custom:tagged_verify",
            "verify_golden_files",
            {
                "tags": {"stringListValue": ["golden_test"]},
                "golden_file": {
                    "stringValue": "//tools/fidl/custom:out.golden"
                },
            },
        )
        parsed = _check_goldens._parse_bazel_golden_rule(rule)
        self.assertIsNotNone(parsed)
        assert parsed is not None
        self.assertFalse(parsed.is_golden_test)
        self.assertSequenceEqual(
            parsed.goldens, ("tools/fidl/custom/out.golden",)
        )


class TestQueryAndRefresh(unittest.TestCase):
    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_query_raises_on_nonzero_exit(
        self, mock_subprocess: mock.MagicMock
    ):
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            args=(), returncode=2, stdout="", stderr="broken BUILD.bazel"
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            root = pathlib.Path(tmpdir)
            _create_bazel_pkg(root, "tools/fidl")
            build_dir = root / "out"
            _write_json(build_dir / "args.json", {})

            with self.assertRaisesRegex(
                _check_goldens._BazelQueryError, "broken BUILD.bazel"
            ):
                _check_goldens._query_bazel_golden_targets(
                    str(build_dir), str(root)
                )

    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_query_keep_going_partial_failure_and_stdout_preamble(
        self, mock_subprocess: mock.MagicMock
    ):
        valid_rule = _make_rule(
            "//tools/fidl/gidl:gidl_golden_tests",
            "verify_golden_files",
            {
                "golden_files": {
                    "stringListValue": ["//tools/fidl/gidl:goldens/cpp.golden"]
                }
            },
        )
        preamble_and_json = "\n".join(
            (
                "fx-bazel: Regenerating workspace due to input file changes!",
                "Done. Made 55983 targets from 3447 files in 28809ms",
                "42",
                json.dumps({"rule": valid_rule}),
            )
        )
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            args=(),
            returncode=3,
            stdout=preamble_and_json,
            stderr="ERROR: Skipping '//broken:pkg': syntax error",
        )

        with tempfile.TemporaryDirectory() as tmpdir:
            root = pathlib.Path(tmpdir)
            _create_bazel_pkg(root, "tools/fidl/gidl")
            build_dir = root / "out"
            _write_json(build_dir / "args.json", {})

            stderr_buf = io.StringIO()
            with mock.patch.object(_check_goldens.sys, "stderr", stderr_buf):
                targets = _check_goldens._query_bazel_golden_targets(
                    str(build_dir), str(root)
                )

        cmd = mock_subprocess.run.call_args.args[0]
        self.assertIn("--keep_going", cmd)
        self.assertIn("partial failures", stderr_buf.getvalue())
        self.assertSequenceEqual(
            tuple(t.label for t in targets),
            ("//tools/fidl/gidl:gidl_golden_tests",),
        )

    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_query_refreshes_when_host_test_suites_change(
        self, mock_subprocess: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmpdir:
            root = pathlib.Path(tmpdir)
            _create_bazel_pkg(root, "tools/fidl")
            build_dir = root / "out"
            _write_json(build_dir / "args.json", {})
            suites_path = build_dir / "bazel_host_test_targets.txt"
            suites_path.write_text("")

            vendor_rule = _make_rule(
                "//vendor/acme:acme_golden_test",
                "host_test",
                {
                    "tags": {"stringListValue": ["golden_test"]},
                    "test_args": {
                        "stringListValue": [
                            "--golden-source-path=vendor/acme/a.golden"
                        ]
                    },
                },
            )
            recorded_queries = []

            def fake_run(cmd: Sequence[str], **_kwargs: Any):
                query_arg = next(
                    arg for arg in cmd if arg.startswith("--query_file=")
                )
                query_text = pathlib.Path(
                    query_arg.split("=", 1)[1]
                ).read_text()
                recorded_queries.append(query_text)
                if len(recorded_queries) == 1:
                    # Simulate `fx-update-bazel-workspace` -> `fx gen` updating
                    # `bazel_host_test_targets.txt`.
                    suites_path.write_text("//vendor/acme:tests\n")
                    return subprocess.CompletedProcess(
                        args=cmd, returncode=0, stdout="", stderr=""
                    )
                return subprocess.CompletedProcess(
                    args=cmd,
                    returncode=0,
                    stdout=json.dumps({"rule": vendor_rule}) + "\n",
                    stderr="",
                )

            mock_subprocess.run.side_effect = fake_run

            targets = _check_goldens._query_bazel_golden_targets(
                str(build_dir), str(root)
            )

        self.assertEqual(len(recorded_queries), 2)
        self.assertNotIn("//vendor/acme:tests", recorded_queries[0])
        self.assertIn("//vendor/acme:tests", recorded_queries[1])
        self.assertSequenceEqual(
            tuple(t.label for t in targets), ("//vendor/acme:acme_golden_test",)
        )


class TestCqueryHelpers(unittest.TestCase):
    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_resolve_configurable_goldens_partial_failure_keeps_valid(
        self, mock_subprocess: mock.MagicMock
    ):
        target_ok = _check_goldens._BazelGoldenTarget(
            label="//tools/fidl/custom:ok",
            rule_class="verify_golden_files",
            goldens=(
                "tools/fidl/custom/a.golden",
                "tools/fidl/custom/b.golden",
            ),
            has_configurable_goldens=True,
        )
        target_broken = _check_goldens._BazelGoldenTarget(
            label="//tools/fidl/custom:broken",
            rule_class="verify_golden_files",
            goldens=("tools/fidl/custom/c.golden",),
            has_configurable_goldens=True,
        )
        payload = {
            "results": [
                {
                    "target": {
                        "rule": {
                            "name": "@@//tools/fidl/custom:ok",
                            "ruleClass": "verify_golden_files",
                            "attribute": [
                                {
                                    "name": "golden_files",
                                    "stringListValue": [
                                        "//tools/fidl/custom:a.golden"
                                    ],
                                }
                            ],
                        }
                    }
                }
            ]
        }
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            args=(),
            returncode=3,
            stdout=json.dumps(payload),
            stderr="analysis failed for //tools/fidl/custom:broken",
        )

        stderr_buf = io.StringIO()
        with mock.patch.object(_check_goldens.sys, "stderr", stderr_buf):
            resolved = _check_goldens._resolve_configurable_goldens(
                (target_ok, target_broken),
                "host",
                ("--config=_remote_analysis",),
            )

        cmd = mock_subprocess.run.call_args.args[0]
        self.assertIn("--config=host", cmd)
        self.assertIn("--keep_going", cmd)
        self.assertIn("--config=_remote_analysis", cmd)
        self.assertNotIn("--config=remote", cmd)
        self.assertSequenceEqual(
            resolved["//tools/fidl/custom:ok"], ("tools/fidl/custom/a.golden",)
        )
        self.assertNotIn("//tools/fidl/custom:broken", resolved)
        self.assertIn("partial analysis failures", stderr_buf.getvalue())

    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_resolve_configurable_goldens_hard_failure_raises(
        self, mock_subprocess: mock.MagicMock
    ):
        target = _check_goldens._BazelGoldenTarget(
            label="//tools/fidl/custom:bad",
            rule_class="verify_golden_files",
            goldens=("tools/fidl/custom/a.golden",),
            has_configurable_goldens=True,
        )
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            args=(), returncode=2, stdout="", stderr="invalid flag"
        )
        with self.assertRaisesRegex(
            _check_goldens._BazelQueryError, "invalid flag"
        ):
            _check_goldens._resolve_configurable_goldens((target,), "host", ())

    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_check_host_compatibility_partial_failure_keeps_valid(
        self, mock_subprocess: mock.MagicMock
    ):
        stdout = (
            json.dumps(
                {
                    "label": "@@//src/foo:host_ok",
                    "compatible": True,
                }
            )
            + "\n"
        )
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            args=(),
            returncode=3,
            stdout=stdout,
            stderr="analysis failed for //src/foo:broken",
        )

        stderr_buf = io.StringIO()
        with mock.patch.object(_check_goldens.sys, "stderr", stderr_buf):
            compat = _check_goldens._check_host_compatibility(
                ("//src/foo:host_ok", "//src/foo:broken"),
                ("--config=_remote_analysis",),
            )

        cmd = mock_subprocess.run.call_args.args[0]
        self.assertIn("--config=host", cmd)
        self.assertIn("--keep_going", cmd)
        self.assertIn("--config=_remote_analysis", cmd)
        self.assertTrue(compat["//src/foo:host_ok"])
        self.assertNotIn("//src/foo:broken", compat)
        self.assertIn("partial analysis failures", stderr_buf.getvalue())

    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_check_host_compatibility_hard_failure_raises(
        self, mock_subprocess: mock.MagicMock
    ):
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            args=(), returncode=1, stdout="", stderr="server crashed"
        )
        with self.assertRaisesRegex(
            _check_goldens._BazelQueryError, "server crashed"
        ):
            _check_goldens._check_host_compatibility(("//src/foo:a",), ())


class TestPlatformClassification(unittest.TestCase):
    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_explicit_and_configurable_tcw_override_host_rule_classes(
        self, mock_subprocess: mock.MagicMock
    ):
        targets = (
            # Explicit Fuchsia constraint on devicetree -> must NOT go to host!
            _check_goldens._BazelGoldenTarget(
                label="//boards/foo:fuchsia_dtb",
                rule_class="devicetree",
                goldens=("boards/foo/foo.dts",),
                target_compatible_with=("@platforms//os:fuchsia",),
            ),
            # Configurable select() target_compatible_with on _golden_go_proto
            # -> must be checked via cquery rather than assuming host!
            _check_goldens._BazelGoldenTarget(
                label="//tools/foo:select_proto",
                rule_class="_golden_go_proto",
                goldens=("tools/foo/foo.pb.go",),
                has_configurable_tcw=True,
            ),
            # Unconstrained devicetree -> host without cquery.
            _check_goldens._BazelGoldenTarget(
                label="//boards/bar:host_dtb",
                rule_class="devicetree",
                goldens=("boards/bar/bar.dts",),
            ),
            # Explicitly host-constrained verify_golden_files -> host without cquery.
            _check_goldens._BazelGoldenTarget(
                label="//tools/fidl/gidl:gidl_golden_tests",
                rule_class="verify_golden_files",
                goldens=("tools/fidl/gidl/goldens/cpp.golden",),
                target_compatible_with=("@platforms//os:linux",),
            ),
            # Unconstrained verify_golden_files -> checked via cquery.
            _check_goldens._BazelGoldenTarget(
                label="//src/foo:unconstrained_verify",
                rule_class="verify_golden_files",
                goldens=("src/foo/foo.golden",),
            ),
        )
        cquery_stdout = "\n".join(
            (
                json.dumps(
                    {
                        "label": "@@//tools/foo:select_proto",
                        "compatible": False,
                    }
                ),
                json.dumps(
                    {
                        "label": "@@//src/foo:unconstrained_verify",
                        "compatible": True,
                    }
                ),
            )
        )
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            args=(), returncode=0, stdout=cquery_stdout, stderr=""
        )

        (
            host_targets,
            fuchsia_targets,
        ) = _check_goldens._classify_build_action_targets(
            targets, ("--config=_remote_analysis",)
        )

        self.assertSequenceEqual(
            tuple(t.label for t in host_targets),
            (
                "//boards/bar:host_dtb",
                "//tools/fidl/gidl:gidl_golden_tests",
                "//src/foo:unconstrained_verify",
            ),
        )
        self.assertSequenceEqual(
            tuple(t.label for t in fuchsia_targets),
            (
                "//boards/foo:fuchsia_dtb",
                "//tools/foo:select_proto",
            ),
        )
        mock_subprocess.run.assert_called_once()
        cmd = mock_subprocess.run.call_args.args[0]
        self.assertIn("--config=host", cmd)
        self.assertIn("--keep_going", cmd)
        self.assertIn("--config=_remote_analysis", cmd)
        self.assertIn("//tools/foo:select_proto", cmd[-1])
        self.assertIn("//src/foo:unconstrained_verify", cmd[-1])
        self.assertNotIn("//boards/foo:fuchsia_dtb", cmd[-1])
        self.assertNotIn("//boards/bar:host_dtb", cmd[-1])


class TestMainEndToEnd(unittest.TestCase):
    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_main_list_dedup_regex_all_and_fuchsia_select(
        self, mock_subprocess: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmpdir:
            root, build_dir = _setup_workspace(
                tmpdir,
                gn_entries=(
                    {
                        "stamp": "obj/gn/covered.stamp",
                        "comparisons": [
                            {"golden": "src/shared/covered.golden"}
                        ],
                    },
                    {
                        "stamp": "obj/gn/manifest.stamp",
                        "comparison_manifest": "manifest.json",
                    },
                ),
                rbe_settings={
                    "final": {
                        "bazel_enable": True,
                        "bazel_exec_strategy": "remote",
                    }
                },
            )
            _write_json(
                build_dir / "manifest.json",
                [{"golden": "src/manifest/dynamic.golden"}],
            )
            query_rules = (
                # Already covered by GN -> must not be listed twice.
                _make_rule(
                    "//src/shared:covered",
                    "verify_golden_files",
                    {
                        "golden_file": {
                            "stringValue": "//src/shared:covered.golden"
                        }
                    },
                ),
                # Bazel-only static host golden.
                _make_rule(
                    "//tools/fidl/gidl:gidl_golden_tests",
                    "verify_golden_files",
                    {
                        "golden_files": {
                            "stringListValue": [
                                "//tools/fidl/gidl:goldens/cpp.golden"
                            ]
                        },
                        "target_compatible_with": {
                            "stringListValue": ["@platforms//os:linux"]
                        },
                    },
                ),
                # Fuchsia configurable list select -> resolved in --list mode!
                _make_rule(
                    "//sdk/custom:fuchsia_select",
                    "verify_golden_files",
                    {
                        "golden_files": {"explicitlySpecified": True},
                        "target_compatible_with": {
                            "stringListValue": ["@platforms//os:fuchsia"]
                        },
                    },
                    rule_inputs=(
                        "//sdk/custom:active.golden",
                        "//sdk/custom:inactive.golden",
                    ),
                ),
            )
            query_stdout = "\n".join(
                json.dumps({"rule": rule}) for rule in query_rules
            )
            cquery_payload = json.dumps(
                {
                    "results": [
                        {
                            "target": {
                                "rule": {
                                    "name": "//sdk/custom:fuchsia_select",
                                    "ruleClass": "verify_golden_files",
                                    "attribute": [
                                        {
                                            "name": "golden_files",
                                            "stringListValue": [
                                                "//sdk/custom:active.golden"
                                            ],
                                        }
                                    ],
                                }
                            }
                        }
                    ]
                }
            )

            def fake_run(cmd: Sequence[str], **_kwargs: Any):
                if cmd[:3] == ("fx", "bazel", "query"):
                    return subprocess.CompletedProcess(
                        args=cmd, returncode=0, stdout=query_stdout, stderr=""
                    )
                if cmd[:3] == ("fx", "bazel", "cquery"):
                    return subprocess.CompletedProcess(
                        args=cmd,
                        returncode=0,
                        stdout=cquery_payload,
                        stderr="",
                    )
                raise AssertionError(f"Unexpected command: {cmd}")

            mock_subprocess.run.side_effect = fake_run

            stdout_buf = io.StringIO()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "FUCHSIA_BUILD_DIR": str(build_dir),
                        "FUCHSIA_DIR": str(root),
                    },
                ),
                mock.patch.object(_check_goldens.sys, "stdout", stdout_buf),
            ):
                exit_code = _check_goldens.main(("--list", "--all"))

        self.assertEqual(exit_code, 0)
        self.assertSequenceEqual(
            stdout_buf.getvalue().splitlines(),
            (
                "src/shared/covered.golden",
                "src/manifest/dynamic.golden",
                "tools/fidl/gidl/goldens/cpp.golden",
                "sdk/custom/active.golden",
            ),
        )
        mock_subprocess.check_call.assert_called_once_with(
            ("fx", "build", "--", "manifest.json")
        )

    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_main_defers_fuchsia_cquery_until_after_host_builds_and_tests(
        self, mock_subprocess: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmpdir:
            root, build_dir = _setup_workspace(
                tmpdir,
                gn_entries=(
                    {
                        "stamp": "obj/gn/a.stamp",
                        "comparisons": [{"golden": "src/gn/a.golden"}],
                    },
                ),
                # Initially RBE disabled; updated during `fx bazel query` to
                # verify `rbe_settings.json` is read AFTER `fx bazel query`.
                rbe_settings={
                    "final": {
                        "bazel_enable": False,
                        "bazel_exec_strategy": "",
                    }
                },
            )
            query_rules = (
                _make_rule(
                    "//tools/fidl/gidl:gidl_golden_tests",
                    "verify_golden_files",
                    {
                        "golden_files": {
                            "stringListValue": [
                                "//tools/fidl/gidl:goldens/cpp.golden"
                            ]
                        },
                        "target_compatible_with": {
                            "stringListValue": ["@platforms//os:linux"]
                        },
                    },
                ),
                _make_rule(
                    "//tools/fidl/fidlc:fidlc_golden_tests",
                    "host_test",
                    {
                        "tags": {"stringListValue": ["golden_test"]},
                        "test_args": {
                            "stringListValue": [
                                "--golden-source-path=tools/fidl/fidlc/goldens/a.golden"
                            ]
                        },
                    },
                ),
                # Unconstrained list-select host target -> classified + resolved
                # under --config=host before host builds.
                _make_rule(
                    "//tools/fidl/host_sel:sel",
                    "verify_golden_files",
                    {"golden_files": {"explicitlySpecified": True}},
                    rule_inputs=(
                        "//tools/fidl/host_sel:active_host.golden",
                        "//tools/fidl/host_sel:inactive_host.golden",
                    ),
                ),
                # Explicit Fuchsia list-select target -> cquery MUST be deferred
                # until AFTER host builds and golden_tests finish!
                _make_rule(
                    "//sdk/fuchsia_sel:sel",
                    "verify_golden_files",
                    {
                        "golden_files": {"explicitlySpecified": True},
                        "target_compatible_with": {
                            "stringListValue": ["@platforms//os:fuchsia"]
                        },
                    },
                    rule_inputs=(
                        "//sdk/fuchsia_sel:active_fuchsia.golden",
                        "//sdk/fuchsia_sel:inactive_fuchsia.golden",
                    ),
                ),
            )
            query_stdout = "\n".join(
                json.dumps({"rule": rule}) for rule in query_rules
            )
            executed_cmds = []

            def fake_run(cmd: Sequence[str], **_kwargs: Any):
                executed_cmds.append(tuple(cmd))
                if cmd[:3] == ("fx", "bazel", "query"):
                    # Simulate `fx bazel` refreshing `rbe_settings.json`.
                    _write_json(
                        build_dir / "rbe_settings.json",
                        {
                            "final": {
                                "bazel_enable": True,
                                "bazel_exec_strategy": "remote",
                            }
                        },
                    )
                    return subprocess.CompletedProcess(
                        args=cmd, returncode=0, stdout=query_stdout, stderr=""
                    )
                if (
                    cmd[:3] == ("fx", "bazel", "cquery")
                    and "--output=starlark" in cmd
                ):
                    return subprocess.CompletedProcess(
                        args=cmd,
                        returncode=0,
                        stdout=json.dumps(
                            {
                                "label": "@@//tools/fidl/host_sel:sel",
                                "compatible": True,
                            }
                        )
                        + "\n",
                        stderr="",
                    )
                if (
                    cmd[:3] == ("fx", "bazel", "cquery")
                    and "--config=host" in cmd
                ):
                    return subprocess.CompletedProcess(
                        args=cmd,
                        returncode=0,
                        stdout=json.dumps(
                            {
                                "results": [
                                    {
                                        "target": {
                                            "rule": {
                                                "name": "//tools/fidl/host_sel:sel",
                                                "ruleClass": "verify_golden_files",
                                                "attribute": [
                                                    {
                                                        "name": "golden_files",
                                                        "stringListValue": [
                                                            "//tools/fidl/host_sel:active_host.golden"
                                                        ],
                                                    }
                                                ],
                                            }
                                        }
                                    }
                                ]
                            }
                        ),
                        stderr="",
                    )
                if (
                    cmd[:3] == ("fx", "bazel", "cquery")
                    and "--config=fuchsia_platform" in cmd
                ):
                    return subprocess.CompletedProcess(
                        args=cmd,
                        returncode=0,
                        stdout=json.dumps(
                            {
                                "results": [
                                    {
                                        "target": {
                                            "rule": {
                                                "name": "//sdk/fuchsia_sel:sel",
                                                "ruleClass": "verify_golden_files",
                                                "attribute": [
                                                    {
                                                        "name": "golden_files",
                                                        "stringListValue": [
                                                            "//sdk/fuchsia_sel:active_fuchsia.golden"
                                                        ],
                                                    }
                                                ],
                                            }
                                        }
                                    }
                                ]
                            }
                        ),
                        stderr="",
                    )
                return subprocess.CompletedProcess(
                    args=cmd, returncode=0, stdout="", stderr=""
                )

            mock_subprocess.run.side_effect = fake_run

            with mock.patch.dict(
                os.environ,
                {
                    "FUCHSIA_BUILD_DIR": str(build_dir),
                    "FUCHSIA_DIR": str(root),
                },
            ):
                exit_code = _check_goldens.main(())

        self.assertEqual(exit_code, 0)
        self.assertEqual(len(executed_cmds), 8)
        # 0: bazel query
        self.assertSequenceEqual(executed_cmds[0][:3], ("fx", "bazel", "query"))
        # 1: host compatibility cquery uses --config=_remote_analysis (from refreshed rbe_settings)
        self.assertSequenceEqual(
            executed_cmds[1][:3], ("fx", "bazel", "cquery")
        )
        self.assertIn("--config=host", executed_cmds[1])
        self.assertIn("--config=_remote_analysis", executed_cmds[1])
        self.assertIn("--keep_going", executed_cmds[1])
        # 2: host configurable cquery
        self.assertSequenceEqual(
            executed_cmds[2][:3], ("fx", "bazel", "cquery")
        )
        self.assertIn("--config=host", executed_cmds[2])
        self.assertIn("--config=_remote_analysis", executed_cmds[2])
        # 3: GN stamps
        self.assertSequenceEqual(
            executed_cmds[3], ("fx", "build", "--", "obj/gn/a.stamp")
        )
        # 4: host builds (static + resolved host select)
        self.assertSequenceEqual(
            executed_cmds[4],
            (
                "fx",
                "build",
                "--host",
                "@//tools/fidl/gidl:gidl_golden_tests",
                "@//tools/fidl/host_sel:sel",
            ),
        )
        # 5: golden_test uses --config=remote (full execution config)
        self.assertSequenceEqual(
            executed_cmds[5],
            (
                "fx",
                "bazel",
                "test",
                "--config=host",
                "--config=remote",
                "--test_output=errors",
                "//tools/fidl/fidlc:fidlc_golden_tests",
            ),
        )
        # 6: DEFERRED fuchsia_platform cquery runs AFTER host builds and tests!
        self.assertSequenceEqual(
            executed_cmds[6][:3], ("fx", "bazel", "cquery")
        )
        self.assertIn("--config=fuchsia_platform", executed_cmds[6])
        self.assertIn("--config=_remote_analysis", executed_cmds[6])
        self.assertIn("--keep_going", executed_cmds[6])
        # 7: fuchsia_platform build
        self.assertSequenceEqual(
            executed_cmds[7],
            ("fx", "build", "--fuchsia_platform", "@//sdk/fuchsia_sel:sel"),
        )

    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_main_deferred_fuchsia_inactive_branch_not_built(
        self, mock_subprocess: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmpdir:
            root, build_dir = _setup_workspace(tmpdir)
            query_rule = _make_rule(
                "//sdk/fuchsia_sel:sel",
                "verify_golden_files",
                {
                    "golden_files": {"explicitlySpecified": True},
                    "target_compatible_with": {
                        "stringListValue": ["@platforms//os:fuchsia"]
                    },
                },
                rule_inputs=(
                    "//sdk/fuchsia_sel:active.golden",
                    "//sdk/fuchsia_sel:inactive_match.golden",
                ),
            )
            executed_cmds = []

            def fake_run(cmd: Sequence[str], **_kwargs: Any):
                executed_cmds.append(tuple(cmd))
                if cmd[:3] == ("fx", "bazel", "query"):
                    return subprocess.CompletedProcess(
                        args=cmd,
                        returncode=0,
                        stdout=json.dumps({"rule": query_rule}) + "\n",
                        stderr="",
                    )
                if cmd[:3] == ("fx", "bazel", "cquery"):
                    return subprocess.CompletedProcess(
                        args=cmd,
                        returncode=0,
                        stdout=json.dumps(
                            {
                                "results": [
                                    {
                                        "target": {
                                            "rule": {
                                                "name": "//sdk/fuchsia_sel:sel",
                                                "ruleClass": "verify_golden_files",
                                                "attribute": [
                                                    {
                                                        "name": "golden_files",
                                                        "stringListValue": [
                                                            "//sdk/fuchsia_sel:active.golden"
                                                        ],
                                                    }
                                                ],
                                            }
                                        }
                                    }
                                ]
                            }
                        ),
                        stderr="",
                    )
                raise AssertionError(f"Unexpected command: {cmd}")

            mock_subprocess.run.side_effect = fake_run

            with mock.patch.dict(
                os.environ,
                {
                    "FUCHSIA_BUILD_DIR": str(build_dir),
                    "FUCHSIA_DIR": str(root),
                },
            ):
                exit_code = _check_goldens.main(("inactive_match",))

        self.assertEqual(exit_code, 0)
        self.assertEqual(len(executed_cmds), 2)
        self.assertSequenceEqual(executed_cmds[0][:3], ("fx", "bazel", "query"))
        self.assertSequenceEqual(
            executed_cmds[1][:3], ("fx", "bazel", "cquery")
        )

    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_main_update_goldens_runs_golden_test_with_update(
        self, mock_subprocess: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmpdir:
            root, build_dir = _setup_workspace(
                tmpdir,
                gn_args={"update_goldens": True},
                rbe_settings={
                    "final": {
                        "bazel_enable": True,
                        "bazel_exec_strategy": "local",
                    }
                },
            )
            query_rule = _make_rule(
                "//tools/fidl/fidlc:fidlc_golden_tests",
                "host_test",
                {
                    "tags": {"stringListValue": ["golden_test"]},
                    "test_args": {
                        "stringListValue": [
                            "--golden-source-path=tools/fidl/fidlc/goldens/bits.json.golden"
                        ]
                    },
                },
            )
            executed_cmds = []

            def fake_run(cmd: Sequence[str], **_kwargs: Any):
                executed_cmds.append(tuple(cmd))
                if cmd[:3] == ("fx", "bazel", "query"):
                    return subprocess.CompletedProcess(
                        args=cmd,
                        returncode=0,
                        stdout=json.dumps({"rule": query_rule}) + "\n",
                        stderr="",
                    )
                return subprocess.CompletedProcess(
                    args=cmd, returncode=0, stdout="", stderr=""
                )

            mock_subprocess.run.side_effect = fake_run

            with mock.patch.dict(
                os.environ,
                {
                    "FUCHSIA_BUILD_DIR": str(build_dir),
                    "FUCHSIA_DIR": str(root),
                },
            ):
                exit_code = _check_goldens.main(("fidlc",))

        self.assertEqual(exit_code, 0)
        self.assertSequenceEqual(
            executed_cmds[1],
            (
                "fx",
                "bazel",
                "run",
                "--config=host",
                "--config=remote_cache_only",
                "//tools/fidl/fidlc:fidlc_golden_tests",
                "--",
                "--update",
            ),
        )

    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_main_bazel_query_failure_exit_behavior(
        self, mock_subprocess: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmpdir:
            root, build_dir = _setup_workspace(
                tmpdir,
                gn_entries=(
                    {
                        "stamp": "obj/gn/a.stamp",
                        "comparisons": [{"golden": "src/gn/a.golden"}],
                    },
                ),
            )
            executed_cmds = []

            def fake_run(cmd: Sequence[str], **_kwargs: Any):
                executed_cmds.append(tuple(cmd))
                if cmd[:3] == ("fx", "bazel", "query"):
                    return subprocess.CompletedProcess(
                        args=cmd, returncode=2, stdout="", stderr="query failed"
                    )
                return subprocess.CompletedProcess(
                    args=cmd, returncode=0, stdout="", stderr=""
                )

            mock_subprocess.run.side_effect = fake_run

            # No GN match -> non-zero exit (1).
            stderr_no_gn = io.StringIO()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "FUCHSIA_BUILD_DIR": str(build_dir),
                        "FUCHSIA_DIR": str(root),
                    },
                ),
                mock.patch.object(_check_goldens.sys, "stderr", stderr_no_gn),
            ):
                rc_no_gn = _check_goldens.main(("no_gn_match",))
            self.assertEqual(rc_no_gn, 1)
            self.assertIn("query failed", stderr_no_gn.getvalue())

            # GN match exists -> warning only, still builds GN stamps.
            executed_cmds.clear()
            stderr_with_gn = io.StringIO()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "FUCHSIA_BUILD_DIR": str(build_dir),
                        "FUCHSIA_DIR": str(root),
                    },
                ),
                mock.patch.object(_check_goldens.sys, "stderr", stderr_with_gn),
            ):
                rc_with_gn = _check_goldens.main(("src/gn/a.golden",))
            self.assertEqual(rc_with_gn, 0)
            self.assertIn(
                "Warning: skipping Bazel golden targets",
                stderr_with_gn.getvalue(),
            )
            self.assertSequenceEqual(
                executed_cmds[-1], ("fx", "build", "--", "obj/gn/a.stamp")
            )

    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_main_regex_filter_and_cquery_hard_error(
        self, mock_subprocess: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmpdir:
            root, build_dir = _setup_workspace(tmpdir)
            query_rules = (
                _make_rule(
                    "//tools/fidl/gidl:gidl_golden_tests",
                    "verify_golden_files",
                    {
                        "golden_files": {
                            "stringListValue": [
                                "//tools/fidl/gidl:goldens/cpp.golden",
                                "//tools/fidl/gidl:goldens/rust.golden",
                            ]
                        },
                        "target_compatible_with": {
                            "stringListValue": ["@platforms//os:linux"]
                        },
                    },
                ),
                _make_rule(
                    "//sdk/broken:sel",
                    "verify_golden_files",
                    {
                        "golden_files": {"explicitlySpecified": True},
                        "target_compatible_with": {
                            "stringListValue": ["@platforms//os:fuchsia"]
                        },
                    },
                    rule_inputs=("//sdk/broken:target.golden",),
                ),
            )
            query_stdout = "\n".join(
                json.dumps({"rule": rule}) for rule in query_rules
            )

            def fake_run(cmd: Sequence[str], **_kwargs: Any):
                if cmd[:3] == ("fx", "bazel", "query"):
                    return subprocess.CompletedProcess(
                        args=cmd, returncode=0, stdout=query_stdout, stderr=""
                    )
                if cmd[:3] == ("fx", "bazel", "cquery"):
                    return subprocess.CompletedProcess(
                        args=cmd, returncode=2, stdout="", stderr="cquery crash"
                    )
                raise AssertionError(f"Unexpected command: {cmd}")

            mock_subprocess.run.side_effect = fake_run

            stdout_buf = io.StringIO()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "FUCHSIA_BUILD_DIR": str(build_dir),
                        "FUCHSIA_DIR": str(root),
                    },
                ),
                mock.patch.object(_check_goldens.sys, "stdout", stdout_buf),
            ):
                rc_regex = _check_goldens.main(
                    ("--list", "--regex", r"rust\.golden$")
                )
            self.assertEqual(rc_regex, 0)
            self.assertSequenceEqual(
                stdout_buf.getvalue().splitlines(),
                ("tools/fidl/gidl/goldens/rust.golden",),
            )

            stderr_buf = io.StringIO()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "FUCHSIA_BUILD_DIR": str(build_dir),
                        "FUCHSIA_DIR": str(root),
                    },
                ),
                mock.patch.object(_check_goldens.sys, "stderr", stderr_buf),
            ):
                rc_err = _check_goldens.main(("--list", "sdk/broken"))
            self.assertEqual(rc_err, 1)
            self.assertIn("cquery crash", stderr_buf.getvalue())

    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_main_partial_cquery_and_empty_select_do_not_fallback_to_rule_inputs(
        self, mock_subprocess: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmpdir:
            root, build_dir = _setup_workspace(tmpdir)
            query_rules = (
                _make_rule(
                    "//sdk/broken:sel",
                    "verify_golden_files",
                    {
                        "golden_files": {"explicitlySpecified": True},
                        "target_compatible_with": {
                            "stringListValue": ["@platforms//os:fuchsia"]
                        },
                    },
                    rule_inputs=("//sdk/broken:stale_branch.golden",),
                ),
                _make_rule(
                    "//sdk/empty:sel",
                    "verify_golden_files",
                    {
                        "golden_files": {"explicitlySpecified": True},
                        "target_compatible_with": {
                            "stringListValue": ["@platforms//os:fuchsia"]
                        },
                    },
                    rule_inputs=("//sdk/empty:inactive_branch.golden",),
                ),
                _make_rule(
                    "//sdk/ok:sel",
                    "verify_golden_files",
                    {
                        "golden_files": {"explicitlySpecified": True},
                        "target_compatible_with": {
                            "stringListValue": ["@platforms//os:fuchsia"]
                        },
                    },
                    rule_inputs=(
                        "//sdk/ok:active.golden",
                        "//sdk/ok:inactive.golden",
                    ),
                ),
            )
            query_stdout = "\n".join(
                json.dumps({"rule": rule}) for rule in query_rules
            )
            # Partial cquery failure (rc=3): `//sdk/broken:sel` omitted,
            # `//sdk/empty:sel` evaluates to [], `//sdk/ok:sel` evaluates to active.
            cquery_stdout = json.dumps(
                {
                    "results": [
                        {
                            "target": {
                                "rule": {
                                    "name": "//sdk/empty:sel",
                                    "ruleClass": "verify_golden_files",
                                    "attribute": [
                                        {
                                            "name": "golden_files",
                                            "stringListValue": [],
                                        }
                                    ],
                                }
                            }
                        },
                        {
                            "target": {
                                "rule": {
                                    "name": "//sdk/ok:sel",
                                    "ruleClass": "verify_golden_files",
                                    "attribute": [
                                        {
                                            "name": "golden_files",
                                            "stringListValue": [
                                                "//sdk/ok:active.golden"
                                            ],
                                        }
                                    ],
                                }
                            }
                        },
                    ]
                }
            )
            executed_cmds = []

            def fake_run(cmd: Sequence[str], **_kwargs: Any):
                executed_cmds.append(tuple(cmd))
                if cmd[:3] == ("fx", "bazel", "query"):
                    return subprocess.CompletedProcess(
                        args=cmd, returncode=0, stdout=query_stdout, stderr=""
                    )
                if cmd[:3] == ("fx", "bazel", "cquery"):
                    return subprocess.CompletedProcess(
                        args=cmd,
                        returncode=3,
                        stdout=cquery_stdout,
                        stderr="analysis failed for //sdk/broken:sel",
                    )
                return subprocess.CompletedProcess(
                    args=cmd, returncode=0, stdout="", stderr=""
                )

            mock_subprocess.run.side_effect = fake_run

            # --list mode: only `sdk/ok/active.golden` is listed.
            stdout_buf = io.StringIO()
            stderr_buf = io.StringIO()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "FUCHSIA_BUILD_DIR": str(build_dir),
                        "FUCHSIA_DIR": str(root),
                    },
                ),
                mock.patch.object(_check_goldens.sys, "stdout", stdout_buf),
                mock.patch.object(_check_goldens.sys, "stderr", stderr_buf),
            ):
                rc_list = _check_goldens.main(("--list",))
            self.assertEqual(rc_list, 0)
            self.assertSequenceEqual(
                stdout_buf.getvalue().splitlines(), ("sdk/ok/active.golden",)
            )

            # Run mode: only `@//sdk/ok:sel` is built (broken/empty skipped).
            executed_cmds.clear()
            stderr_run = io.StringIO()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "FUCHSIA_BUILD_DIR": str(build_dir),
                        "FUCHSIA_DIR": str(root),
                    },
                ),
                mock.patch.object(_check_goldens.sys, "stderr", stderr_run),
            ):
                rc_run = _check_goldens.main(())
            self.assertEqual(rc_run, 0)
            self.assertSequenceEqual(
                executed_cmds[-1],
                ("fx", "build", "--fuchsia_platform", "@//sdk/ok:sel"),
            )

    @mock.patch.object(
        _check_goldens, "subprocess", autospec=True, spec_set=True
    )
    def test_main_single_select_none_branch_resolves_via_cquery_without_args_json(
        self, mock_subprocess: mock.MagicMock
    ):
        with tempfile.TemporaryDirectory() as tmpdir:
            root = pathlib.Path(tmpdir)
            _create_bazel_pkg(root, "build/tools/foo")
            build_dir = root / "out" / "default"
            _write_json(build_dir / "golden_files.json", [])
            # Intentionally omit args.json to verify query/list does not read
            # current_build_target_api_level from GN args.json.
            query_rule = _make_rule(
                "//build/tools/foo:maybe_golden",
                "verify_golden_files",
                {
                    "golden_file": {
                        "type": "LABEL",
                        "explicitlySpecified": True,
                    },
                    "$config_dependencies": {
                        "type": "LABEL_LIST",
                        "stringListValue": ["//src/cond:is_enabled"],
                    },
                    "$verify_script": {
                        "type": "LABEL",
                        "stringValue": "//build/testing:verify_golden_files",
                    },
                    "target_compatible_with": {
                        "type": "LABEL_LIST",
                        "stringListValue": ["@platforms//os:linux"],
                    },
                },
                rule_inputs=(
                    "//src/cond:is_enabled",
                    "//build/testing:verify_golden_files",
                    "//build/tools/foo:a.golden",
                ),
            )
            # Active branch is None -> `golden_file` has no stringValue in cquery.
            cquery_stdout = json.dumps(
                {
                    "results": [
                        {
                            "target": {
                                "rule": {
                                    "name": "//build/tools/foo:maybe_golden",
                                    "ruleClass": "verify_golden_files",
                                    "attribute": [
                                        {
                                            "name": "golden_file",
                                            "type": "LABEL",
                                        }
                                    ],
                                }
                            }
                        }
                    ]
                }
            )
            executed_cmds = []

            def fake_run(cmd: Sequence[str], **_kwargs: Any):
                executed_cmds.append(tuple(cmd))
                if cmd[:3] == ("fx", "bazel", "query"):
                    return subprocess.CompletedProcess(
                        args=cmd,
                        returncode=0,
                        stdout=json.dumps({"rule": query_rule}) + "\n",
                        stderr="",
                    )
                if cmd[:3] == ("fx", "bazel", "cquery"):
                    return subprocess.CompletedProcess(
                        args=cmd, returncode=0, stdout=cquery_stdout, stderr=""
                    )
                raise AssertionError(f"Unexpected command: {cmd}")

            mock_subprocess.run.side_effect = fake_run

            # Searching for the config_setting name must NOT trigger cquery.
            with mock.patch.dict(
                os.environ,
                {
                    "FUCHSIA_BUILD_DIR": str(build_dir),
                    "FUCHSIA_DIR": str(root),
                },
            ):
                rc_cond = _check_goldens.main(("--list", "is_enabled"))
            self.assertEqual(rc_cond, 0)
            self.assertEqual(len(executed_cmds), 1)
            self.assertSequenceEqual(
                executed_cmds[0][:3], ("fx", "bazel", "query")
            )

            # Searching for the golden under //build/ DOES trigger cquery, and
            # because the None branch is active, nothing is listed or built.
            executed_cmds.clear()
            stdout_buf = io.StringIO()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "FUCHSIA_BUILD_DIR": str(build_dir),
                        "FUCHSIA_DIR": str(root),
                    },
                ),
                mock.patch.object(_check_goldens.sys, "stdout", stdout_buf),
            ):
                rc_list = _check_goldens.main(("--list", "build/tools/foo"))
            self.assertEqual(rc_list, 0)
            self.assertEqual(stdout_buf.getvalue(), "")
            self.assertEqual(len(executed_cmds), 2)
            self.assertSequenceEqual(
                executed_cmds[1][:3], ("fx", "bazel", "cquery")
            )


if __name__ == "__main__":
    unittest.main()
