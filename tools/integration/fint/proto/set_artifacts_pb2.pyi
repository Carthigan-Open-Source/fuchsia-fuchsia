# Copyright 2021 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from google.protobuf.internal import containers as _containers
from google.protobuf import descriptor as _descriptor
from google.protobuf import message as _message
from collections.abc import Iterable as _Iterable, Mapping as _Mapping
from typing import ClassVar as _ClassVar, Optional as _Optional, Union as _Union

DESCRIPTOR: _descriptor.FileDescriptor

class SetArtifacts(_message.Message):
    __slots__ = ("failure_summary", "gn_trace_path", "skip_build", "metadata", "enable_rbe", "build_event_service", "build_event_service_ninja", "experiment_specs", "enabled_experiments")
    class Metadata(_message.Message):
        __slots__ = ("board", "compilation_mode", "product", "target_arch", "variants")
        BOARD_FIELD_NUMBER: _ClassVar[int]
        COMPILATION_MODE_FIELD_NUMBER: _ClassVar[int]
        PRODUCT_FIELD_NUMBER: _ClassVar[int]
        TARGET_ARCH_FIELD_NUMBER: _ClassVar[int]
        VARIANTS_FIELD_NUMBER: _ClassVar[int]
        board: str
        compilation_mode: str
        product: str
        target_arch: str
        variants: _containers.RepeatedScalarFieldContainer[str]
        def __init__(self, board: _Optional[str] = ..., compilation_mode: _Optional[str] = ..., product: _Optional[str] = ..., target_arch: _Optional[str] = ..., variants: _Optional[_Iterable[str]] = ...) -> None: ...
    FAILURE_SUMMARY_FIELD_NUMBER: _ClassVar[int]
    GN_TRACE_PATH_FIELD_NUMBER: _ClassVar[int]
    SKIP_BUILD_FIELD_NUMBER: _ClassVar[int]
    METADATA_FIELD_NUMBER: _ClassVar[int]
    ENABLE_RBE_FIELD_NUMBER: _ClassVar[int]
    BUILD_EVENT_SERVICE_FIELD_NUMBER: _ClassVar[int]
    BUILD_EVENT_SERVICE_NINJA_FIELD_NUMBER: _ClassVar[int]
    EXPERIMENT_SPECS_FIELD_NUMBER: _ClassVar[int]
    ENABLED_EXPERIMENTS_FIELD_NUMBER: _ClassVar[int]
    failure_summary: str
    gn_trace_path: str
    skip_build: bool
    metadata: SetArtifacts.Metadata
    enable_rbe: bool
    build_event_service: str
    build_event_service_ninja: str
    experiment_specs: _containers.RepeatedScalarFieldContainer[str]
    enabled_experiments: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, failure_summary: _Optional[str] = ..., gn_trace_path: _Optional[str] = ..., skip_build: _Optional[bool] = ..., metadata: _Optional[_Union[SetArtifacts.Metadata, _Mapping]] = ..., enable_rbe: _Optional[bool] = ..., build_event_service: _Optional[str] = ..., build_event_service_ninja: _Optional[str] = ..., experiment_specs: _Optional[_Iterable[str]] = ..., enabled_experiments: _Optional[_Iterable[str]] = ...) -> None: ...
