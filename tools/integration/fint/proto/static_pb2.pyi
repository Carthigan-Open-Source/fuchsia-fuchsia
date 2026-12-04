# Copyright 2020 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from google.protobuf.internal import containers as _containers
from google.protobuf.internal import enum_type_wrapper as _enum_type_wrapper
from google.protobuf import descriptor as _descriptor
from google.protobuf import message as _message
from collections.abc import Iterable as _Iterable
from typing import ClassVar as _ClassVar, Optional as _Optional, Union as _Union

DESCRIPTOR: _descriptor.FileDescriptor

class Static(_message.Message):
    __slots__ = ("compilation_mode", "board", "product", "gn_args", "ninja_targets", "universe_packages", "host_labels", "target_arch", "variants", "include_prebuilt_binary_manifests", "include_generated_sources", "tools", "skip_if_unaffected", "test_durations_file", "default_test_durations_file", "ide_files", "json_ide_scripts", "export_rust_project", "rust_rbe_enable", "cxx_rbe_enable", "incremental", "include_default_ninja_target", "use_temporary_go_cache", "include_lint_targets", "ninja_args", "hermetic_test_packages", "test_packages", "e2e_test_labels", "host_test_labels", "developer_test_labels", "build_only_labels", "link_rbe_enable", "bazel_rbe_enable", "build_event_service", "main_pb_label", "build_event_service_ninja", "disable_xattr_for_rbe", "target_labels", "experiments")
    class CompilationMode(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
        __slots__ = ()
        COMPILATION_MODE_UNSPECIFIED: _ClassVar[Static.CompilationMode]
        COMPILATION_MODE_DEBUG: _ClassVar[Static.CompilationMode]
        COMPILATION_MODE_RELEASE: _ClassVar[Static.CompilationMode]
        COMPILATION_MODE_BALANCED: _ClassVar[Static.CompilationMode]
        COMPILATION_MODE_SANITIZER: _ClassVar[Static.CompilationMode]
    COMPILATION_MODE_UNSPECIFIED: Static.CompilationMode
    COMPILATION_MODE_DEBUG: Static.CompilationMode
    COMPILATION_MODE_RELEASE: Static.CompilationMode
    COMPILATION_MODE_BALANCED: Static.CompilationMode
    COMPILATION_MODE_SANITIZER: Static.CompilationMode
    class Arch(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
        __slots__ = ()
        ARCH_UNSPECIFIED: _ClassVar[Static.Arch]
        ARM64: _ClassVar[Static.Arch]
        X64: _ClassVar[Static.Arch]
        RISCV64: _ClassVar[Static.Arch]
    ARCH_UNSPECIFIED: Static.Arch
    ARM64: Static.Arch
    X64: Static.Arch
    RISCV64: Static.Arch
    class LintTargets(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
        __slots__ = ()
        NO_LINT_TARGETS: _ClassVar[Static.LintTargets]
        ALL_LINT_TARGETS: _ClassVar[Static.LintTargets]
        AFFECTED_LINT_TARGETS: _ClassVar[Static.LintTargets]
    NO_LINT_TARGETS: Static.LintTargets
    ALL_LINT_TARGETS: Static.LintTargets
    AFFECTED_LINT_TARGETS: Static.LintTargets
    COMPILATION_MODE_FIELD_NUMBER: _ClassVar[int]
    BOARD_FIELD_NUMBER: _ClassVar[int]
    PRODUCT_FIELD_NUMBER: _ClassVar[int]
    GN_ARGS_FIELD_NUMBER: _ClassVar[int]
    NINJA_TARGETS_FIELD_NUMBER: _ClassVar[int]
    UNIVERSE_PACKAGES_FIELD_NUMBER: _ClassVar[int]
    HOST_LABELS_FIELD_NUMBER: _ClassVar[int]
    TARGET_ARCH_FIELD_NUMBER: _ClassVar[int]
    VARIANTS_FIELD_NUMBER: _ClassVar[int]
    INCLUDE_PREBUILT_BINARY_MANIFESTS_FIELD_NUMBER: _ClassVar[int]
    INCLUDE_GENERATED_SOURCES_FIELD_NUMBER: _ClassVar[int]
    TOOLS_FIELD_NUMBER: _ClassVar[int]
    SKIP_IF_UNAFFECTED_FIELD_NUMBER: _ClassVar[int]
    TEST_DURATIONS_FILE_FIELD_NUMBER: _ClassVar[int]
    DEFAULT_TEST_DURATIONS_FILE_FIELD_NUMBER: _ClassVar[int]
    IDE_FILES_FIELD_NUMBER: _ClassVar[int]
    JSON_IDE_SCRIPTS_FIELD_NUMBER: _ClassVar[int]
    EXPORT_RUST_PROJECT_FIELD_NUMBER: _ClassVar[int]
    RUST_RBE_ENABLE_FIELD_NUMBER: _ClassVar[int]
    CXX_RBE_ENABLE_FIELD_NUMBER: _ClassVar[int]
    INCREMENTAL_FIELD_NUMBER: _ClassVar[int]
    INCLUDE_DEFAULT_NINJA_TARGET_FIELD_NUMBER: _ClassVar[int]
    USE_TEMPORARY_GO_CACHE_FIELD_NUMBER: _ClassVar[int]
    INCLUDE_LINT_TARGETS_FIELD_NUMBER: _ClassVar[int]
    NINJA_ARGS_FIELD_NUMBER: _ClassVar[int]
    HERMETIC_TEST_PACKAGES_FIELD_NUMBER: _ClassVar[int]
    TEST_PACKAGES_FIELD_NUMBER: _ClassVar[int]
    E2E_TEST_LABELS_FIELD_NUMBER: _ClassVar[int]
    HOST_TEST_LABELS_FIELD_NUMBER: _ClassVar[int]
    DEVELOPER_TEST_LABELS_FIELD_NUMBER: _ClassVar[int]
    BUILD_ONLY_LABELS_FIELD_NUMBER: _ClassVar[int]
    LINK_RBE_ENABLE_FIELD_NUMBER: _ClassVar[int]
    BAZEL_RBE_ENABLE_FIELD_NUMBER: _ClassVar[int]
    BUILD_EVENT_SERVICE_FIELD_NUMBER: _ClassVar[int]
    MAIN_PB_LABEL_FIELD_NUMBER: _ClassVar[int]
    BUILD_EVENT_SERVICE_NINJA_FIELD_NUMBER: _ClassVar[int]
    DISABLE_XATTR_FOR_RBE_FIELD_NUMBER: _ClassVar[int]
    TARGET_LABELS_FIELD_NUMBER: _ClassVar[int]
    EXPERIMENTS_FIELD_NUMBER: _ClassVar[int]
    compilation_mode: Static.CompilationMode
    board: str
    product: str
    gn_args: _containers.RepeatedScalarFieldContainer[str]
    ninja_targets: _containers.RepeatedScalarFieldContainer[str]
    universe_packages: _containers.RepeatedScalarFieldContainer[str]
    host_labels: _containers.RepeatedScalarFieldContainer[str]
    target_arch: Static.Arch
    variants: _containers.RepeatedScalarFieldContainer[str]
    include_prebuilt_binary_manifests: bool
    include_generated_sources: bool
    tools: _containers.RepeatedScalarFieldContainer[str]
    skip_if_unaffected: bool
    test_durations_file: str
    default_test_durations_file: str
    ide_files: _containers.RepeatedScalarFieldContainer[str]
    json_ide_scripts: _containers.RepeatedScalarFieldContainer[str]
    export_rust_project: bool
    rust_rbe_enable: bool
    cxx_rbe_enable: bool
    incremental: bool
    include_default_ninja_target: bool
    use_temporary_go_cache: bool
    include_lint_targets: Static.LintTargets
    ninja_args: _containers.RepeatedScalarFieldContainer[str]
    hermetic_test_packages: _containers.RepeatedScalarFieldContainer[str]
    test_packages: _containers.RepeatedScalarFieldContainer[str]
    e2e_test_labels: _containers.RepeatedScalarFieldContainer[str]
    host_test_labels: _containers.RepeatedScalarFieldContainer[str]
    developer_test_labels: _containers.RepeatedScalarFieldContainer[str]
    build_only_labels: _containers.RepeatedScalarFieldContainer[str]
    link_rbe_enable: bool
    bazel_rbe_enable: bool
    build_event_service: str
    main_pb_label: str
    build_event_service_ninja: str
    disable_xattr_for_rbe: bool
    target_labels: _containers.RepeatedScalarFieldContainer[str]
    experiments: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, compilation_mode: _Optional[_Union[Static.CompilationMode, str]] = ..., board: _Optional[str] = ..., product: _Optional[str] = ..., gn_args: _Optional[_Iterable[str]] = ..., ninja_targets: _Optional[_Iterable[str]] = ..., universe_packages: _Optional[_Iterable[str]] = ..., host_labels: _Optional[_Iterable[str]] = ..., target_arch: _Optional[_Union[Static.Arch, str]] = ..., variants: _Optional[_Iterable[str]] = ..., include_prebuilt_binary_manifests: _Optional[bool] = ..., include_generated_sources: _Optional[bool] = ..., tools: _Optional[_Iterable[str]] = ..., skip_if_unaffected: _Optional[bool] = ..., test_durations_file: _Optional[str] = ..., default_test_durations_file: _Optional[str] = ..., ide_files: _Optional[_Iterable[str]] = ..., json_ide_scripts: _Optional[_Iterable[str]] = ..., export_rust_project: _Optional[bool] = ..., rust_rbe_enable: _Optional[bool] = ..., cxx_rbe_enable: _Optional[bool] = ..., incremental: _Optional[bool] = ..., include_default_ninja_target: _Optional[bool] = ..., use_temporary_go_cache: _Optional[bool] = ..., include_lint_targets: _Optional[_Union[Static.LintTargets, str]] = ..., ninja_args: _Optional[_Iterable[str]] = ..., hermetic_test_packages: _Optional[_Iterable[str]] = ..., test_packages: _Optional[_Iterable[str]] = ..., e2e_test_labels: _Optional[_Iterable[str]] = ..., host_test_labels: _Optional[_Iterable[str]] = ..., developer_test_labels: _Optional[_Iterable[str]] = ..., build_only_labels: _Optional[_Iterable[str]] = ..., link_rbe_enable: _Optional[bool] = ..., bazel_rbe_enable: _Optional[bool] = ..., build_event_service: _Optional[str] = ..., main_pb_label: _Optional[str] = ..., build_event_service_ninja: _Optional[str] = ..., disable_xattr_for_rbe: _Optional[bool] = ..., target_labels: _Optional[_Iterable[str]] = ..., experiments: _Optional[_Iterable[str]] = ...) -> None: ...
