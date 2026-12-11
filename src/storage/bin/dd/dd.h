// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_STORAGE_BIN_DD_DD_H_
#define SRC_STORAGE_BIN_DD_DD_H_

#include <lib/zx/result.h>

#include <cstddef>
#include <optional>
#include <ostream>
#include <span>
#include <string>
#include <string_view>

namespace dd {

struct DdOptions {
  bool use_count = false;
  size_t count = 0;
  size_t input_bs = 512;
  size_t input_skip = 0;
  size_t output_bs = 512;
  size_t output_seek = 0;
  std::string input;
  std::string output;
};

// Writes CLI usage information to |out|.
void PrintUsage(std::ostream& out);

// Parses a formatted size string from |s| (supporting suffixes c, w, b, kB, K, MB, M, xM, GB, G).
// Returns ZX_ERR_INVALID_ARGS for malformed strings or ZX_ERR_OUT_OF_RANGE on overflow.
zx::result<size_t> ParseSize(std::string_view s);

// Parses command-line arguments |args| (including argv[0]).
// Returns zx::ok(std::nullopt) when --help is requested (after printing usage to |out|),
// zx::ok(options) on valid arguments, or an error after printing diagnostics to |err|.
zx::result<std::optional<DdOptions>> ParseArgs(std::span<const std::string_view> args,
                                               std::ostream& out, std::ostream& err);

// Returns true if |path| refers to a fuchsia.storage.block.Block device.
bool IsBlockPath(std::string_view path);

// Returns true if |path| refers to a fuchsia.hardware.skipblock.SkipBlock device.
bool IsSkipBlockPath(std::string_view path);

// Runs the dd utility with |args| (including argv[0]), writing normal output to |out| and
// diagnostics to |err|.
zx::result<> Run(std::span<const std::string_view> args, std::ostream& out, std::ostream& err);

}  // namespace dd

#endif  // SRC_STORAGE_BIN_DD_DD_H_
