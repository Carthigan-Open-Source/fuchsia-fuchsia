// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_ZXDUMP_FUZZER_UTIL_H_
#define SRC_LIB_ZXDUMP_FUZZER_UTIL_H_

#include <unistd.h>

#include <algorithm>
#include <cstddef>
#include <cstdio>
#include <span>
#include <vector>

#include <fbl/unique_fd.h>
#include <zstd/zstd.h>

namespace zxdump::testing {

inline void AppendBytes(std::vector<std::byte>& out, std::span<const std::byte> bytes) {
  out.insert(out.end(), bytes.begin(), bytes.end());
}

// Creates an anonymous seekable, mmap-capable file descriptor populated with
// `data` and positioned at offset 0.  Returns an invalid fd on failure.
inline fbl::unique_fd MakeFuzzerFile(std::span<const std::byte> data) {
  FILE* tmp = tmpfile();
  if (!tmp) {
    return {};
  }
  if (!data.empty() && fwrite(data.data(), 1, data.size(), tmp) != data.size()) {
    fclose(tmp);
    return {};
  }
  if (fflush(tmp) != 0 || fseek(tmp, 0, SEEK_SET) != 0) {
    fclose(tmp);
    return {};
  }
  fbl::unique_fd fd{dup(fileno(tmp))};
  fclose(tmp);
  return fd;
}

// Maximum payload written synchronously into a pipe without a reader thread.
// POSIX guarantees PIPE_BUF >= 512 (4096 on Linux/Fuchsia).
inline constexpr size_t kMaxFuzzerPipeBytes = 4096;

// Creates a non-seekable pipe read fd containing `data` (clamped to
// kMaxFuzzerPipeBytes) with the write end already closed.
inline fbl::unique_fd MakeFuzzerPipe(std::span<const std::byte> data) {
  data = data.subspan(0, std::min(data.size(), kMaxFuzzerPipeBytes));
  int pipefd[2];
  if (pipe(pipefd) != 0) {
    return {};
  }
  size_t written = 0;
  while (written < data.size()) {
    ssize_t n = write(pipefd[1], data.data() + written, data.size() - written);
    if (n <= 0) {
      close(pipefd[0]);
      close(pipefd[1]);
      return {};
    }
    written += static_cast<size_t>(n);
  }
  close(pipefd[1]);
  return fbl::unique_fd{pipefd[0]};
}

// Compresses `data` into a single zstd frame at fast level 1.
inline std::vector<std::byte> CompressZstd(std::span<const std::byte> data) {
  const size_t bound = ZSTD_compressBound(data.size());
  std::vector<std::byte> out(bound);
  const size_t compressed = ZSTD_compress(out.data(), out.size(), data.data(), data.size(), 1);
  if (ZSTD_isError(compressed)) {
    return {};
  }
  out.resize(compressed);
  return out;
}

}  // namespace zxdump::testing

#endif  // SRC_LIB_ZXDUMP_FUZZER_UTIL_H_
