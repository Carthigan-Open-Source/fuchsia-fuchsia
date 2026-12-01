# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests that fuchsia_product() forwards common attributes to its internal targets."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")

_RuleAttrsInfo = provider(
    doc = "Common rule attributes of the target the aspect is applied to.",
    fields = {
        "testonly": "The target's `testonly` value.",
        "tags": "The target's `tags` value.",
        "target_compatible_with": "Labels in the target's `target_compatible_with`.",
    },
)

def _rule_attrs_aspect_impl(_target, ctx):
    return [_RuleAttrsInfo(
        testonly = ctx.rule.attr.testonly,
        tags = ctx.rule.attr.tags,
        target_compatible_with = [t.label for t in ctx.rule.attr.target_compatible_with],
    )]

_rule_attrs_aspect = aspect(
    implementation = _rule_attrs_aspect_impl,
)

def _fuchsia_product_attrs_test_impl(ctx):
    env = analysistest.begin(ctx)
    attrs = analysistest.target_under_test(env)[_RuleAttrsInfo]

    asserts.true(env, attrs.testonly, "Expected testonly = True to be forwarded")
    for tag in ctx.attr.expected_tags:
        asserts.true(
            env,
            tag in attrs.tags,
            "Expected tag %r to be forwarded, got %s" % (tag, attrs.tags),
        )
    for constraint in ctx.attr.expected_target_compatible_with:
        asserts.true(
            env,
            constraint.label in attrs.target_compatible_with,
            "Expected %s in target_compatible_with, got %s" % (
                constraint.label,
                attrs.target_compatible_with,
            ),
        )

    return analysistest.end(env)

fuchsia_product_attrs_test = analysistest.make(
    _fuchsia_product_attrs_test_impl,
    doc = """Checks the common attributes of a testonly fuchsia_product() internal target.""",
    attrs = {
        "expected_tags": attr.string_list(
            doc = "Tags the target under test must have.",
        ),
        "expected_target_compatible_with": attr.label_list(
            doc = "Constraint values the target under test must be compatible with.",
        ),
    },
    extra_target_under_test_aspects = [_rule_attrs_aspect],
)
