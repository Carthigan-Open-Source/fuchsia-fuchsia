# Copyright 2020 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from google.protobuf.internal import containers as _containers
from google.protobuf import descriptor as _descriptor
from google.protobuf import message as _message
from collections.abc import Iterable as _Iterable, Mapping as _Mapping
from typing import ClassVar as _ClassVar, Optional as _Optional, Union as _Union

DESCRIPTOR: _descriptor.FileDescriptor

class Context(_message.Message):
    __slots__ = ("checkout_dir", "build_dir", "artifact_dir", "changed_files", "sdk_id", "release_version", "clang_toolchain_dir", "gcc_toolchain_dir", "rust_toolchain_dir", "collect_coverage", "job_count", "skip_ninja_noop_check", "pgo_profile_path", "rust_bindgen_dir", "crubit_dir")
    class ChangedFile(_message.Message):
        __slots__ = ("path",)
        PATH_FIELD_NUMBER: _ClassVar[int]
        path: str
        def __init__(self, path: _Optional[str] = ...) -> None: ...
    CHECKOUT_DIR_FIELD_NUMBER: _ClassVar[int]
    BUILD_DIR_FIELD_NUMBER: _ClassVar[int]
    ARTIFACT_DIR_FIELD_NUMBER: _ClassVar[int]
    CHANGED_FILES_FIELD_NUMBER: _ClassVar[int]
    SDK_ID_FIELD_NUMBER: _ClassVar[int]
    RELEASE_VERSION_FIELD_NUMBER: _ClassVar[int]
    CLANG_TOOLCHAIN_DIR_FIELD_NUMBER: _ClassVar[int]
    GCC_TOOLCHAIN_DIR_FIELD_NUMBER: _ClassVar[int]
    RUST_TOOLCHAIN_DIR_FIELD_NUMBER: _ClassVar[int]
    COLLECT_COVERAGE_FIELD_NUMBER: _ClassVar[int]
    JOB_COUNT_FIELD_NUMBER: _ClassVar[int]
    SKIP_NINJA_NOOP_CHECK_FIELD_NUMBER: _ClassVar[int]
    PGO_PROFILE_PATH_FIELD_NUMBER: _ClassVar[int]
    RUST_BINDGEN_DIR_FIELD_NUMBER: _ClassVar[int]
    CRUBIT_DIR_FIELD_NUMBER: _ClassVar[int]
    checkout_dir: str
    build_dir: str
    artifact_dir: str
    changed_files: _containers.RepeatedCompositeFieldContainer[Context.ChangedFile]
    sdk_id: str
    release_version: str
    clang_toolchain_dir: str
    gcc_toolchain_dir: str
    rust_toolchain_dir: str
    collect_coverage: bool
    job_count: int
    skip_ninja_noop_check: bool
    pgo_profile_path: str
    rust_bindgen_dir: str
    crubit_dir: str
    def __init__(self, checkout_dir: _Optional[str] = ..., build_dir: _Optional[str] = ..., artifact_dir: _Optional[str] = ..., changed_files: _Optional[_Iterable[_Union[Context.ChangedFile, _Mapping]]] = ..., sdk_id: _Optional[str] = ..., release_version: _Optional[str] = ..., clang_toolchain_dir: _Optional[str] = ..., gcc_toolchain_dir: _Optional[str] = ..., rust_toolchain_dir: _Optional[str] = ..., collect_coverage: _Optional[bool] = ..., job_count: _Optional[int] = ..., skip_ninja_noop_check: _Optional[bool] = ..., pgo_profile_path: _Optional[str] = ..., rust_bindgen_dir: _Optional[str] = ..., crubit_dir: _Optional[str] = ...) -> None: ...
