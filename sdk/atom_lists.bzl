# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Lists of targets included in the Fuchsia IDK."""

visibility(["//build/bazel/rules/idk/private"])

STABLE_CC_SOURCE_LIBRARY_ATOMS = [
    # buildifier: keep sorted
    "//sdk/lib/async:async-cpp_idk",
    "//sdk/lib/async:async_idk",
    "//sdk/lib/async-loop:async-loop-cpp_idk",
    "//sdk/lib/async-loop:async-loop_idk",
    "//sdk/lib/async-loop-testing/cpp:cpp_idk",
    "//sdk/lib/async-testing:async-testing_idk",
    "//sdk/lib/async_patterns/cpp:cpp_idk",
    "//sdk/lib/async_patterns/testing/cpp:cpp_idk",
    "//sdk/lib/component/incoming/cpp:cpp_idk",
    "//sdk/lib/component/outgoing/cpp:cpp_idk",
    "//sdk/lib/driver/component/cpp:cpp_idk",
    "//sdk/lib/driver/component/cpp:node_idk",
    "//sdk/lib/driver/devfs/cpp:cpp_idk",
    "//sdk/lib/driver/fake-bti/cpp:cpp_idk",
    "//sdk/lib/driver/fake-mmio-reg/cpp:cpp_idk",
    "//sdk/lib/driver/fake-object/cpp:cpp_idk",
    "//sdk/lib/driver/incoming/cpp:cpp_idk",
    "//sdk/lib/driver/logging/cpp:cpp_idk",
    "//sdk/lib/driver/mmio/cpp:cpp_idk",
    "//sdk/lib/driver/mock-mmio/cpp:cpp_idk",
    "//sdk/lib/driver/node/cpp:cpp_idk",
    "//sdk/lib/driver/outgoing/cpp:cpp_idk",
    "//sdk/lib/driver/runtime:driver_runtime_cpp_idk",
    "//sdk/lib/driver/runtime:driver_runtime_env_cpp_idk",
    "//sdk/lib/driver/runtime:driver_runtime_env_idk",
    "//sdk/lib/driver/runtime:driver_runtime_idk",
    "//sdk/lib/driver/runtime:driver_runtime_testing_idk",
    "//sdk/lib/driver/runtime/testing/cpp:cpp_idk",
    "//sdk/lib/driver/symbols:symbols_idk",
    "//sdk/lib/driver/testing/cpp:cpp_idk",
    "//sdk/lib/driver/testing/cpp:scoped_global_logger_idk",
    "//sdk/lib/fidl:fidl_idk",
    "//sdk/lib/fidl/cpp:cpp_base_idk",
    "//sdk/lib/fidl/cpp:cpp_idk",
    "//sdk/lib/fidl/cpp:hlcpp_conversion_idk",
    "//sdk/lib/fidl/cpp:natural_ostream_idk",
    "//sdk/lib/fidl/cpp/wire:wire_idk",
    "//sdk/lib/fidl/hlcpp:hlcpp_base_idk",
    "//sdk/lib/fidl/hlcpp:hlcpp_idk",
    "//sdk/lib/fidl/hlcpp:hlcpp_sync_idk",
    "//sdk/lib/fidl_base:fidl_base_idk",
    "//sdk/lib/fidl_driver:fidl_driver_idk",
    "//sdk/lib/fidl_driver:fidl_driver_natural_idk",
    "//sdk/lib/fidl_driver:fidl_driver_transport_idk",
    "//sdk/lib/fit:fit_idk",
    "//sdk/lib/fit-promise:fit-promise_idk",
    "//sdk/lib/images/cpp:cpp_idk",
    "//sdk/lib/inspect/component/cpp:cpp_idk",
    "//sdk/lib/magma_common:magma_common_idk",
    "//sdk/lib/media/cpp:cpp_idk",
    "//sdk/lib/media/cpp:no_converters_idk",
    "//sdk/lib/stdcompat:stdcompat_idk",
    "//sdk/lib/sys/component/cpp/testing:cpp_library_idk",
    "//sdk/lib/sys/cpp:cpp_idk",
    "//sdk/lib/sys/cpp/testing:cpp_idk",
    "//sdk/lib/sys/service/cpp:cpp_idk",
    "//sdk/lib/syslog/cpp:cpp_idk",
    "//sdk/lib/syslog/structured_backend:structured_backend_idk",
    "//sdk/lib/ui/scenic/cpp:cpp_idk",
    "//sdk/lib/ui/scenic/cpp/testing:testing_idk",
    "//sdk/lib/utf-utils:utf-utils_idk",
    "//sdk/lib/vfs/cpp:cpp_idk",
    "//sdk/lib/virtgralloc:virtgralloc_headers_idk",
    "//sdk/lib/zbi-format:zbi-format_idk",
    "//zircon/system/ulib/hwreg:hwreg_public_idk",
    "//zircon/system/ulib/inspect:inspect_idk",
    "//zircon/system/ulib/mmio-ptr:mmio-ptr_idk",
    "//zircon/system/ulib/sync:sync-cpp_idk",
    "//zircon/system/ulib/trace:trace-headersonly_idk",
    "//zircon/system/ulib/trace:trace_idk",
    "//zircon/system/ulib/trace-engine:trace-engine-headersonly_idk",
    "//zircon/system/ulib/trace-reader:trace-reader_idk",
    "//zircon/system/ulib/trace-vthread:trace-vthread-headersonly_idk",
    "//zircon/system/ulib/zx:zx_idk",
]

UNSTABLE_CC_SOURCE_LIBRARY_ATOMS = [
    # buildifier: keep sorted
    "//sdk/lib/driver/fake-clock/cpp:cpp_idk",
    "//sdk/lib/driver/fake-gpio/cpp:cpp_idk",
    "//sdk/lib/driver/fake-interconnect/cpp:cpp_idk",
    "//sdk/lib/driver/fake-pin/cpp:cpp_idk",
    "//sdk/lib/driver/fake-platform-device/cpp:cpp_idk",
    "//sdk/lib/driver/fake-powerdomain/cpp:cpp_idk",
    "//sdk/lib/driver/fake-reset/cpp:cpp_idk",
    "//sdk/lib/driver/fake-resource/cpp:cpp_idk",
    "//sdk/lib/driver/fake-vreg/cpp:cpp_idk",
    "//sdk/lib/driver/metadata/cpp:cpp_idk",
    # TODO(https://fxbug.dev/444519345): Stabilize or remove `driver_mmio_testing_cpp`.
    "//sdk/lib/driver/mmio/testing/cpp:cpp_idk",
    "//sdk/lib/driver/pci/cpp:cpp_idk",
    "//sdk/lib/driver/platform-device/cpp:cpp_idk",
    "//sdk/lib/driver/power/cpp:cpp_idk",
    "//sdk/lib/driver/resource-vote/cpp:cpp_idk",
    "//sdk/lib/driver_test_realm:internal_server_cpp_idk",
    "//sdk/lib/memory_barriers:memory_barriers_idk",
    "//sdk/lib/power/state_recorder/cpp:cpp_idk",
    # TODO(https://fxbug.dev/444521390): Stabilize or remove `vmo_store`.
    "//src/lib/vmo_store:vmo_store_idk",
    # TODO(https://fxbug.dev/444521390): Remove `fbl` from the IDK.
    "//zircon/system/ulib/fbl:fbl_idk",
    # TODO(https://fxbug.dev/444521390): Stabilize or remove `fzl`.
    "//zircon/system/ulib/fzl:fzl_idk",
]

ALL_CC_SOURCE_LIBRARY_ATOMS = STABLE_CC_SOURCE_LIBRARY_ATOMS + UNSTABLE_CC_SOURCE_LIBRARY_ATOMS

CC_PREBUILT_SHARED_LIBRARY_ATOMS = [
    # buildifier: keep sorted
    "//sdk/lib/async-default:async-default_idk",
    "//sdk/lib/fdio:fdio_idk",
    "//sdk/lib/svc:svc_idk",
    "//sdk/lib/syslog/cpp:backend_fuchsia_globals_idk",
    "//sdk/lib/vfs/internal:vfs_internal_idk",
    "//src/devices/bin/driver_runtime:driver_runtime_idk",
    "//src/memory/heapdump/instrumentation:instrumentation_idk",
    "//src/memory/sampler/instrumentation:instrumentation_idk",
    "//zircon/system/ulib/trace-engine:trace-engine_idk",
    "//zircon/system/ulib/trace-provider:trace-provider-so_idk",
]

CC_PREBUILT_STATIC_LIBRARY_ATOMS = [
    # buildifier: keep sorted
    "//sdk/lib/async-loop:async-loop-default_idk",
    "//zircon/system/ulib/sync:sync_idk",
    "//zircon/system/ulib/trace-vthread:trace-vthread_idk",
]

ALL_CC_PREBUILT_LIBRARY_ATOMS = CC_PREBUILT_SHARED_LIBRARY_ATOMS + CC_PREBUILT_STATIC_LIBRARY_ATOMS

DATA_ATOMS = [
    # buildifier: keep sorted
]

# Lists of FIDL targets are defined in //sdk/fidl/BUILD.bazel.

BUILD_HOST_TOOLS_ATOMS = [
    # buildifier: keep sorted
    "//src/starnix/tools/gen_android_starnix_container:gen_android_starnix_container_bin_idk",
    "//src/storage/minfs/tools:minfs_idk",
    "//tools/cmc:cmc_idk",
    "//tools/fidl/fidlc:fidl-format_idk",
    "//tools/fidl/fidlc:fidlc_idk",
    "//tools/fidl/fidlgen_cpp:fidlgen_cpp_idk",
    "//tools/fidl/fidlgen_hlcpp:fidlgen_hlcpp_idk",
    "//tools/orchestrate:orchestrate_idk",
]

_NON_BUILD_HOST_TOOLS_ATOMS_REQUIRED_BY_BAZEL_SDK = [
    # buildifier: keep sorted
    "//build/assembly/tools/assembly_config:assembly_config_idk",
    "//src/developer/ffx/frontends/ffx:ffx_idk",
    "//tools/symbolizer:symbolizer_idk",
    "//zircon/tools/merkleroot:merkleroot_idk",
]

NON_BUILD_HOST_TOOLS_ATOMS = _NON_BUILD_HOST_TOOLS_ATOMS_REQUIRED_BY_BAZEL_SDK + [
    # buildifier: keep sorted
    "//src/developer/debug/zxdb:zxdb_idk",
    "//src/performance/trace2json:bin_idk",
    "//src/sys/pkg/bin/far:host_idk",
    "//src/sys/pkg/testing/fake-omaha-client:fake-omaha-client_idk",
    "//tools/net/device-finder:device-finder_idk",
]

ALL_HOST_TOOL_ATOMS = BUILD_HOST_TOOLS_ATOMS + NON_BUILD_HOST_TOOLS_ATOMS

BUILD_FFX_TOOLS_ATOMS = [
    # buildifier: keep sorted
    "//src/developer/ffx/plugins/assembly:ffx_assembly_tool_idk",
    "//src/developer/ffx/plugins/package:ffx_package_tool_idk",
]

_NON_BUILD_FFX_TOOLS_ATOMS_REQUIRED_BY_BAZEL_SDK = [
    # buildifier: keep sorted
    "//src/developer/ffx/plugins/product:ffx_product_tool_idk",
    "//src/developer/ffx/plugins/product_bundle:ffx_product_bundle_tool_idk",
    "//src/developer/ffx/tools/driver:ffx_driver_tool_idk",
]

NON_BUILD_FFX_TOOLS_ATOMS = _NON_BUILD_FFX_TOOLS_ATOMS_REQUIRED_BY_BAZEL_SDK + [
    # buildifier: keep sorted
    "//src/developer/ffx/plugins/component:ffx_component_tool_idk",
    "//src/developer/ffx/plugins/coverage:ffx_coverage_tool_idk",
    "//src/developer/ffx/plugins/debug:ffx_debug_plugin_tool_idk",
    "//src/developer/ffx/plugins/emulator:ffx_emulator_tool_idk",
    "//src/developer/ffx/plugins/fuzz:ffx_fuzz_tool_idk",
    "//src/developer/ffx/plugins/inspect:ffx_inspect_tool_idk",
    "//src/developer/ffx/plugins/log:ffx_log_tool_idk",
    "//src/developer/ffx/plugins/process:ffx_process_tool_idk",
    "//src/developer/ffx/plugins/profile:ffx_profile_tool_idk",
    "//src/developer/ffx/plugins/repository:ffx_repository_tool_idk",
    "//src/developer/ffx/plugins/session:ffx_session_tool_idk",
    "//src/developer/ffx/plugins/setui:ffx_setui_tool_idk",
    "//src/developer/ffx/plugins/test:ffx_test_tool_idk",
    "//src/developer/ffx/plugins/trace:ffx_trace_tool_idk",
    "//src/developer/ffx/plugins/wlan:ffx_wlan_tool_idk",
    "//src/developer/ffx/tools/starnix:ffx_starnix_idk",
]

ALL_FFX_TOOL_ATOMS = BUILD_FFX_TOOLS_ATOMS + NON_BUILD_FFX_TOOLS_ATOMS

NOOP_ATOMS_LIST = [
    # buildifier: keep sorted
    "//sdk/lib/zircon-assert:zircon-assert_idk",
    "//src/zircon/lib/zircon:zircon_idk",
]
