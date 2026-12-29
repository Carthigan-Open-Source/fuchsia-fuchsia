# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Common functions (re-exported from @fuchsia_rules_common//licenses:common.bzl)."""

load(
    "@fuchsia_rules_common//licenses:common.bzl",
    _bool_dict = "bool_dict",
    _check_is_target = "check_is_target",
    _check_type = "check_type",
    _is_label = "is_label",
    _is_same_package = "is_same_package",
    _is_target = "is_target",
    _to_file_path = "to_file_path",
    _to_label_str = "to_label_str",
    _to_package_str = "to_package_str",
)

bool_dict = _bool_dict
check_is_target = _check_is_target
check_type = _check_type
is_label = _is_label
is_same_package = _is_same_package
is_target = _is_target
to_file_path = _to_file_path
to_label_str = _to_label_str
to_package_str = _to_package_str
