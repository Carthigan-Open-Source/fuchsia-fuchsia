# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Private rule to generate test fshost configuration component manifests."""

visibility("private")

# LINT.IfChange(default_fshost_config)
_DEFAULT_FSHOST_CONFIG = {
    "blobfs": True,
    "blob_max_bytes": 0,
    "check_filesystems": True,
    "data": True,
    "data_max_bytes": 0,
    "disable_block_watcher": False,
    "factory": False,
    "fvm": True,
    "ramdisk_image": False,
    "fxfs_blob": True,
    "fxfs_crypt_url": "fuchsia-boot:///fxfs-crypt#meta/fxfs-crypt.cm",
    "gpt": True,
    "gpt_all": False,
    "merge_super_and_userdata": False,
    "no_zxcrypt": False,
    "fvm_slice_size": 8388608,
    "blobfs_initial_inodes": 0,
    "blobfs_use_deprecated_padded_format": False,
    "data_filesystem_format": "fxfs",
    "format_data_on_corruption": True,
    "disable_automount": False,
    "starnix_volume_name": "",
    "inline_crypto": False,
    "provision_fxfs": False,
    "startup_profiling_seconds": 0,
}
# LINT.ThenChange(//src/storage/fshost/generated_fshost_config.gni:default_fshost_config)

def _generate_fshost_config_cml_impl(ctx):
    config = dict(_DEFAULT_FSHOST_CONFIG)
    overrides = json.decode(ctx.attr.overrides_json)
    config.update(overrides)
    if "use_driver_blob_paging" not in config:
        config["use_driver_blob_paging"] = config["fxfs_blob"]

    overrides_file = ctx.actions.declare_file(ctx.label.name + "_values.json")
    ctx.actions.write(overrides_file, json.encode(config))

    out_cml = ctx.actions.declare_file(ctx.label.name + ".cml")
    ctx.actions.run(
        executable = ctx.executable._generator,
        arguments = [
            "--schema",
            ctx.file.schema.path,
            "--overrides",
            overrides_file.path,
            "--output",
            out_cml.path,
        ],
        inputs = [ctx.file.schema, overrides_file],
        outputs = [out_cml],
        mnemonic = "GenerateFshostConfigCml",
    )
    return [DefaultInfo(files = depset([out_cml]))]

generate_fshost_config_cml = rule(
    implementation = _generate_fshost_config_cml_impl,
    doc = "Generates an fshost config capability component manifest from meta/config.cml.",
    attrs = {
        "overrides_json": attr.string(
            doc = "JSON object of fshost config overrides.",
            default = "{}",
        ),
        "schema": attr.label(
            doc = "Fshost config schema CML file.",
            default = "//src/storage/fshost:meta/config.cml",
            allow_single_file = [".cml"],
        ),
        "_generator": attr.label(
            doc = "Tool generating config capability component manifests.",
            default = "//src/starnix/build:generate_container_config_component",
            executable = True,
            cfg = "exec",
        ),
    },
)
