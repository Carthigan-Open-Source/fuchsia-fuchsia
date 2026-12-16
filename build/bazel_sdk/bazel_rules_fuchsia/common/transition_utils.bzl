# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Common utilities for transition functions."""

load(
    "@fuchsia_rules_common//:transition_utils.bzl",
    _EXCLUDE_TOOLCHAIN_TAGS_ATTRS = "EXCLUDE_TOOLCHAIN_TAGS_ATTRS",
    _FEATURES_LIST_TRANSITION_ATTRS = "FEATURES_LIST_TRANSITION_ATTRS",
    _TRANSITIVE_FEATURES_ATTRS = "TRANSITIVE_FEATURES_ATTRS",
    _VARIANT_TAGS = "VARIANT_TAGS",
    _apply_features_list = "apply_features_list",
    _compute_transitioned_features = "compute_transitioned_features",
    _features_list_transition = "features_list_transition",
    _normalize_features_list = "normalize_features_list",
    _remove_command_line_option_values = "remove_command_line_option_values",
    _resolve_exclude_toolchain_tags = "resolve_exclude_toolchain_tags",
    _set_command_line_option_value = "set_command_line_option_value",
)

set_command_line_option_value = _set_command_line_option_value
remove_command_line_option_values = _remove_command_line_option_values
normalize_features_list = _normalize_features_list
compute_transitioned_features = _compute_transitioned_features
resolve_exclude_toolchain_tags = _resolve_exclude_toolchain_tags
EXCLUDE_TOOLCHAIN_TAGS_ATTRS = _EXCLUDE_TOOLCHAIN_TAGS_ATTRS
FEATURES_LIST_TRANSITION_ATTRS = _FEATURES_LIST_TRANSITION_ATTRS
TRANSITIVE_FEATURES_ATTRS = _TRANSITIVE_FEATURES_ATTRS
VARIANT_TAGS = _VARIANT_TAGS
features_list_transition = _features_list_transition
apply_features_list = _apply_features_list
