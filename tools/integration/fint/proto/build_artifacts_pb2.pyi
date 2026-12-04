# Copyright 2021 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from google.protobuf import struct_pb2 as _struct_pb2
from google.protobuf.internal import containers as _containers
from google.protobuf import descriptor as _descriptor
from google.protobuf import message as _message
from collections.abc import Iterable as _Iterable, Mapping as _Mapping
from typing import ClassVar as _ClassVar, Optional as _Optional, Union as _Union

DESCRIPTOR: _descriptor.FileDescriptor

class NinjaActionMetrics(_message.Message):
    __slots__ = ("initial_actions", "final_actions", "actions_by_type")
    class ActionsByTypeEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: int
        def __init__(self, key: _Optional[str] = ..., value: _Optional[int] = ...) -> None: ...
    INITIAL_ACTIONS_FIELD_NUMBER: _ClassVar[int]
    FINAL_ACTIONS_FIELD_NUMBER: _ClassVar[int]
    ACTIONS_BY_TYPE_FIELD_NUMBER: _ClassVar[int]
    initial_actions: int
    final_actions: int
    actions_by_type: _containers.ScalarMap[str, int]
    def __init__(self, initial_actions: _Optional[int] = ..., final_actions: _Optional[int] = ..., actions_by_type: _Optional[_Mapping[str, int]] = ...) -> None: ...

class DebugFile(_message.Message):
    __slots__ = ("path", "upload_dest")
    PATH_FIELD_NUMBER: _ClassVar[int]
    UPLOAD_DEST_FIELD_NUMBER: _ClassVar[int]
    path: str
    upload_dest: str
    def __init__(self, path: _Optional[str] = ..., upload_dest: _Optional[str] = ...) -> None: ...

class BuildArtifacts(_message.Message):
    __slots__ = ("failure_summary", "built_images", "ninjatrace_json_files", "buildstats_json_files", "ninja_duration_seconds", "ninja_action_metrics", "log_files", "debug_files", "build_not_affected", "affected_tests", "non_fatal_failures")
    class LogFilesEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: str
        def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ...) -> None: ...
    class NonFatalFailuresEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: str
        def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ...) -> None: ...
    FAILURE_SUMMARY_FIELD_NUMBER: _ClassVar[int]
    BUILT_IMAGES_FIELD_NUMBER: _ClassVar[int]
    NINJATRACE_JSON_FILES_FIELD_NUMBER: _ClassVar[int]
    BUILDSTATS_JSON_FILES_FIELD_NUMBER: _ClassVar[int]
    NINJA_DURATION_SECONDS_FIELD_NUMBER: _ClassVar[int]
    NINJA_ACTION_METRICS_FIELD_NUMBER: _ClassVar[int]
    LOG_FILES_FIELD_NUMBER: _ClassVar[int]
    DEBUG_FILES_FIELD_NUMBER: _ClassVar[int]
    BUILD_NOT_AFFECTED_FIELD_NUMBER: _ClassVar[int]
    AFFECTED_TESTS_FIELD_NUMBER: _ClassVar[int]
    NON_FATAL_FAILURES_FIELD_NUMBER: _ClassVar[int]
    failure_summary: str
    built_images: _containers.RepeatedCompositeFieldContainer[_struct_pb2.Struct]
    ninjatrace_json_files: _containers.RepeatedScalarFieldContainer[str]
    buildstats_json_files: _containers.RepeatedScalarFieldContainer[str]
    ninja_duration_seconds: int
    ninja_action_metrics: NinjaActionMetrics
    log_files: _containers.ScalarMap[str, str]
    debug_files: _containers.RepeatedCompositeFieldContainer[DebugFile]
    build_not_affected: bool
    affected_tests: _containers.RepeatedScalarFieldContainer[str]
    non_fatal_failures: _containers.ScalarMap[str, str]
    def __init__(self, failure_summary: _Optional[str] = ..., built_images: _Optional[_Iterable[_Union[_struct_pb2.Struct, _Mapping]]] = ..., ninjatrace_json_files: _Optional[_Iterable[str]] = ..., buildstats_json_files: _Optional[_Iterable[str]] = ..., ninja_duration_seconds: _Optional[int] = ..., ninja_action_metrics: _Optional[_Union[NinjaActionMetrics, _Mapping]] = ..., log_files: _Optional[_Mapping[str, str]] = ..., debug_files: _Optional[_Iterable[_Union[DebugFile, _Mapping]]] = ..., build_not_affected: _Optional[bool] = ..., affected_tests: _Optional[_Iterable[str]] = ..., non_fatal_failures: _Optional[_Mapping[str, str]] = ...) -> None: ...
