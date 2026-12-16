// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/bin/dd/dd.h"

#include <fcntl.h>
#include <fidl/fuchsia.hardware.skipblock/cpp/wire.h>
#include <fidl/fuchsia.storage.block/cpp/wire.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/fzl/owned-vmo-mapper.h>
#include <lib/zx/clock.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>
#include <lib/zx/vmo.h>
#include <unistd.h>
#include <zircon/errors.h>
#include <zircon/rights.h>
#include <zircon/status.h>

#include <algorithm>
#include <array>
#include <cerrno>
#include <charconv>
#include <cstdint>
#include <format>
#include <limits>
#include <memory>
#include <optional>
#include <ostream>
#include <ranges>
#include <span>
#include <string>
#include <string_view>
#include <system_error>
#include <utility>
#include <variant>

#include <fbl/unique_fd.h>
#include <safemath/checked_math.h>

#include "src/storage/lib/block_client/cpp/client.h"
#include "src/storage/lib/buffer/owned_vmoid.h"

namespace dd {
namespace {

template <class... Ts>
struct Overloaded : Ts... {
  using Ts::operator()...;
};
template <class... Ts>
Overloaded(Ts...) -> Overloaded<Ts...>;

constexpr std::array<std::pair<std::string_view, uint64_t>, 11> kSizeSuffixes = {{
    {"", 1},
    {"c", 1},
    {"w", 2},
    {"b", 512},
    {"kB", 1000},
    {"K", uint64_t{1} << 10},
    {"MB", uint64_t{1000} * 1000},
    {"M", uint64_t{1} << 20},
    {"xM", uint64_t{1} << 20},
    {"GB", uint64_t{1000} * 1000 * 1000},
    {"G", uint64_t{1} << 30},
}};

// Returns true and advances |arg| past |prefix| if |arg| starts with |prefix|.
bool ConsumePrefix(std::string_view& arg, std::string_view prefix) {
  if (arg.starts_with(prefix)) {
    arg.remove_prefix(prefix.size());
    return true;
  }
  return false;
}

zx_status_t ErrnoToStatus(int err_no) {
  switch (err_no) {
    case ENOENT:
      return ZX_ERR_NOT_FOUND;
    case EACCES:
    case EROFS:
      return ZX_ERR_ACCESS_DENIED;
    case EISDIR:
      return ZX_ERR_NOT_FILE;
    case EINVAL:
      return ZX_ERR_INVALID_ARGS;
    case ENOSPC:
      return ZX_ERR_NO_SPACE;
    default:
      return ZX_ERR_IO;
  }
}

struct SkipBlockClientInfo {
  fidl::ClientEnd<fuchsia_hardware_skipblock::SkipBlock> client;
  size_t block_size = 0;
  uint64_t block_count = 0;
};

zx::result<SkipBlockClientInfo> GetSkipBlockClient(std::string_view path) {
  zx::result client = component::Connect<fuchsia_hardware_skipblock::SkipBlock>(path);
  if (client.is_error()) {
    return client.take_error();
  }
  fidl::WireResult res = fidl::WireCall(*client)->GetPartitionInfo();
  if (!res.ok()) {
    return zx::error(res.status());
  }
  if (res.value().status != ZX_OK) {
    return zx::error(res.value().status);
  }
  if (res.value().partition_info.block_size_bytes == 0) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  return zx::ok(SkipBlockClientInfo{
      .client = std::move(*client),
      .block_size = res.value().partition_info.block_size_bytes,
      .block_count = res.value().partition_info.partition_block_count,
  });
}

struct BlockClientInfo {
  std::unique_ptr<block_client::Client> client;
  size_t block_size = 0;
  uint64_t block_count = 0;
};

zx::result<BlockClientInfo> GetBlockClient(std::string_view path) {
  zx::result client = component::Connect<fuchsia_storage_block::Block>(path);
  if (client.is_error()) {
    return client.take_error();
  }
  fidl::WireResult info = fidl::WireCall(*client)->GetInfo();
  if (!info.ok()) {
    return zx::error(info.status());
  }
  if (info->is_error()) {
    return info->take_error();
  }
  if (info->value()->info.block_size == 0) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  auto [session, server] = fidl::Endpoints<fuchsia_storage_block::Session>::Create();
  if (fidl::OneWayStatus result = fidl::WireCall(*client)->OpenSession(std::move(server));
      !result.ok()) {
    return zx::error(result.status());
  }
  fidl::WireResult fifo_result = fidl::WireCall(session)->GetFifo();
  if (!fifo_result.ok()) {
    return zx::error(fifo_result.status());
  }
  fit::result fifo_response = fifo_result.value();
  if (fifo_response.is_error()) {
    return fifo_response.take_error();
  }
  return zx::ok(BlockClientInfo{
      .client = std::make_unique<block_client::Client>(std::move(session),
                                                       std::move(fifo_response.value()->fifo)),
      .block_size = info->value()->info.block_size,
      .block_count = info->value()->info.block_count,
  });
}

class Target {
 public:
  enum class Mode {
    kRead,
    kWrite,
  };

  Target(Target&&) = default;
  Target& operator=(Target&&) = delete;
  Target(const Target&) = delete;
  Target& operator=(const Target&) = delete;

  static zx::result<Target> Open(std::string_view path, size_t target_block_size, Mode mode,
                                 std::ostream& err) {
    if (IsSkipBlockPath(path)) {
      zx::result info = GetSkipBlockClient(path);
      if (info.is_error()) {
        return info.take_error();
      }
      if (target_block_size % info->block_size != 0) {
        err << std::format("Block size ({}) must be a multiple of device's blksize {}\n",
                           target_block_size, info->block_size);
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
      return zx::ok(Target(
          SkipBlockState{
              .client = std::move(info->client),
              .block_count = info->block_count,
          },
          target_block_size, info->block_size));
    }
    if (IsBlockPath(path)) {
      zx::result info = GetBlockClient(path);
      if (info.is_error()) {
        return info.take_error();
      }
      if (target_block_size % info->block_size != 0) {
        err << std::format("Block size ({}) must be a multiple of device's blksize {}\n",
                           target_block_size, info->block_size);
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
      return zx::ok(Target(
          BlockState{
              .client = std::move(info->client),
              .block_count = info->block_count,
          },
          target_block_size, info->block_size));
    }
    // Use regular file I/O for the rest.
    std::string path_str(path);
    fbl::unique_fd fd(mode == Mode::kRead ? open(path_str.c_str(), O_RDONLY)
                                          : open(path_str.c_str(), O_RDWR | O_CREAT, 0644));
    if (!fd) {
      return zx::error(ErrnoToStatus(errno));
    }
    return zx::ok(Target(FileState{.fd = std::move(fd)}, target_block_size, target_block_size));
  }

  zx::result<> SetBuffer(const fzl::OwnedVmoMapper& vmo) {
    buf_size_ = vmo.size();
    return std::visit(Overloaded{
                          [&](FileState& file) -> zx::result<> {
                            file.buf = vmo.start();
                            return zx::ok();
                          },
                          [&](BlockState& block) -> zx::result<> {
                            zx::result vmoid = block.client->RegisterVmo(vmo.vmo());
                            if (vmoid.is_error()) {
                              return vmoid.take_error();
                            }
                            block.vmoid = std::move(*vmoid);
                            return zx::ok();
                          },
                          [&](SkipBlockState& skip_block) -> zx::result<> {
                            skip_block.vmo = vmo.vmo().borrow();
                            return zx::ok();
                          },
                      },
                      state_);
  }

  zx::result<> ReadOne() {
    uint32_t nblocks = 0;
    if (!safemath::CheckDiv(buf_size_, block_size_).AssignIfValid(&nblocks)) {
      return zx::error(ZX_ERR_OUT_OF_RANGE);
    }
    zx::result<> status = std::visit(
        Overloaded{
            [&](FileState& file) -> zx::result<> {
              ssize_t res = read(file.fd.get(), file.buf, buf_size_);
              if (res < 0) {
                return zx::error(ErrnoToStatus(errno));
              }
              if (res == 0) {
                return zx::error(ZX_ERR_STOP);
              }
              if (static_cast<size_t>(res) < buf_size_) {
                return zx::error(ZX_ERR_IO);
              }
              return zx::ok();
            },
            [&](BlockState& block) -> zx::result<> {
              if (cur_block_ >= block.block_count) {
                return zx::error(ZX_ERR_STOP);
              }
              uint64_t end_block = 0;
              if (!safemath::CheckAdd(cur_block_, nblocks).AssignIfValid(&end_block) ||
                  end_block > block.block_count) {
                return zx::error(ZX_ERR_OUT_OF_RANGE);
              }
              BlockFifoRequest request{
                  .command = {.opcode = BLOCK_OPCODE_READ, .flags = 0},
                  .vmoid = block.vmoid.get(),
                  .length = nblocks,
                  .vmo_offset = 0,
                  .dev_offset = cur_block_,
              };
              return zx::make_result(block.client->Transaction(&request, 1));
            },
            [&](SkipBlockState& skip_block) -> zx::result<> {
              if (cur_block_ >= skip_block.block_count) {
                return zx::error(ZX_ERR_STOP);
              }
              uint64_t end_block = 0;
              if (!safemath::CheckAdd(cur_block_, nblocks).AssignIfValid(&end_block) ||
                  end_block > skip_block.block_count ||
                  cur_block_ > std::numeric_limits<uint32_t>::max()) {
                return zx::error(ZX_ERR_OUT_OF_RANGE);
              }
              zx::vmo vmo;
              if (zx_status_t dup_status = skip_block.vmo->duplicate(ZX_RIGHT_SAME_RIGHTS, &vmo);
                  dup_status != ZX_OK) {
                return zx::error(dup_status);
              }
              fuchsia_hardware_skipblock::wire::ReadWriteOperation op{
                  .vmo = std::move(vmo),
                  .vmo_offset = 0,
                  .block = static_cast<uint32_t>(cur_block_),
                  .block_count = nblocks,
              };
              fidl::WireResult res = fidl::WireCall(skip_block.client)->Read(std::move(op));
              if (!res.ok()) {
                return zx::error(res.status());
              }
              return zx::make_result(res.value().status);
            },
        },
        state_);
    if (status.is_ok()) {
      cur_block_ += nblocks;
    }
    return status;
  }

  zx::result<> WriteOne() {
    uint32_t nblocks = 0;
    if (!safemath::CheckDiv(buf_size_, block_size_).AssignIfValid(&nblocks)) {
      return zx::error(ZX_ERR_OUT_OF_RANGE);
    }
    zx::result<> status = std::visit(
        Overloaded{
            [&](FileState& file) -> zx::result<> {
              ssize_t res = write(file.fd.get(), file.buf, buf_size_);
              if (res < 0) {
                return zx::error(ErrnoToStatus(errno));
              }
              if (static_cast<size_t>(res) < buf_size_) {
                return zx::error(ZX_ERR_IO);
              }
              return zx::ok();
            },
            [&](BlockState& block) -> zx::result<> {
              uint64_t end_block = 0;
              if (!safemath::CheckAdd(cur_block_, nblocks).AssignIfValid(&end_block) ||
                  end_block > block.block_count) {
                return zx::error(ZX_ERR_OUT_OF_RANGE);
              }
              BlockFifoRequest request{
                  .command = {.opcode = BLOCK_OPCODE_WRITE, .flags = 0},
                  .vmoid = block.vmoid.get(),
                  .length = nblocks,
                  .vmo_offset = 0,
                  .dev_offset = cur_block_,
              };
              return zx::make_result(block.client->Transaction(&request, 1));
            },
            [&](SkipBlockState& skip_block) -> zx::result<> {
              uint64_t end_block = 0;
              if (!safemath::CheckAdd(cur_block_, nblocks).AssignIfValid(&end_block) ||
                  end_block > skip_block.block_count ||
                  cur_block_ > std::numeric_limits<uint32_t>::max()) {
                return zx::error(ZX_ERR_OUT_OF_RANGE);
              }
              zx::vmo vmo;
              if (zx_status_t dup_status = skip_block.vmo->duplicate(ZX_RIGHT_SAME_RIGHTS, &vmo);
                  dup_status != ZX_OK) {
                return zx::error(dup_status);
              }
              fuchsia_hardware_skipblock::wire::ReadWriteOperation op{
                  .vmo = std::move(vmo),
                  .vmo_offset = 0,
                  .block = static_cast<uint32_t>(cur_block_),
                  .block_count = nblocks,
              };
              fidl::WireResult res = fidl::WireCall(skip_block.client)->Write(std::move(op));
              if (!res.ok()) {
                return zx::error(res.status());
              }
              return zx::make_result(res.value().status);
            },
        },
        state_);
    if (status.is_ok()) {
      cur_block_ += nblocks;
    }
    return status;
  }

  zx::result<> Seek(uint64_t block) {
    if (auto* file = std::get_if<FileState>(&state_)) {
      off_t seek = 0;
      if (!safemath::CheckMul(block, target_block_size_).AssignIfValid(&seek)) {
        return zx::error(ZX_ERR_OUT_OF_RANGE);
      }
      if (lseek(file->fd.get(), seek, SEEK_SET) != seek) {
        return zx::error(ErrnoToStatus(errno));
      }
      cur_block_ = block;
      return zx::ok();
    }
    const uint64_t device_blocks_per_target_block = target_block_size_ / block_size_;
    if (!safemath::CheckMul(block, device_blocks_per_target_block).AssignIfValid(&cur_block_)) {
      return zx::error(ZX_ERR_OUT_OF_RANGE);
    }
    return zx::ok();
  }

 private:
  struct FileState {
    fbl::unique_fd fd;
    void* buf = nullptr;
  };

  struct BlockState {
    std::unique_ptr<block_client::Client> client;
    // Must be declared after |client| so it detaches before |client| closes its session.
    storage::OwnedVmoid vmoid;
    uint64_t block_count = 0;
  };

  struct SkipBlockState {
    fidl::ClientEnd<fuchsia_hardware_skipblock::SkipBlock> client;
    zx::unowned_vmo vmo;
    uint64_t block_count = 0;
  };

  using State = std::variant<FileState, BlockState, SkipBlockState>;

  Target(State state, uint64_t target_block_size, uint64_t block_size)
      : state_(std::move(state)), target_block_size_(target_block_size), block_size_(block_size) {}

  State state_;
  uint64_t buf_size_ = 0;
  uint64_t target_block_size_ = 0;
  uint64_t block_size_ = 0;
  uint64_t cur_block_ = 0;
};

}  // namespace

void PrintUsage(std::ostream& out) {
  out << "Usage: dd [OPTIONS]\n"
         "dd can be used to convert and copy files\n"
         " bs=BYTES  : read and write BYTES bytes at a time\n"
         " count=N   : copy only N input blocks\n"
         " ibs=BYTES : read BYTES bytes at a time (default: 512)\n"
         " if=FILE   : read from FILE instead of stdin\n"
         " obs=BYTES : write BYTES bytes at a time (default: 512)\n"
         " of=FILE   : write to FILE instead of stdout\n"
         " seek=N    : skip N obs-sized blocks at start of output\n"
         " skip=N    : skip N ibs-sized blocks at start of input\n"
         " conv=sync : pad input to input block size\n"
         " N and BYTES may be followed by the following multiplicitive\n"
         " suffixes: c = 1, w = 2, b = 512, kB = 1000, K = 1024,\n"
         "           MB = 1000 * 1000, M = 1024 * 1024, xM = M,\n"
         "           GB = 1000 * 1000 * 1000, G = 1024 * 1024 * 1024\n"
         " --help : Show this help message\n";
}

zx::result<size_t> ParseSize(std::string_view s) {
  if (s.empty() || s.front() < '0' || s.front() > '9') {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  size_t parsed = 0;
  const char* begin = s.data();
  const char* end = begin + s.size();
  auto [ptr, ec] = std::from_chars(begin, end, parsed);
  if (ec == std::errc::result_out_of_range) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  if (ec != std::errc{}) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  std::string_view suffix(ptr, static_cast<size_t>(end - ptr));
  auto it = std::ranges::find(kSizeSuffixes, suffix, &std::pair<std::string_view, uint64_t>::first);
  if (it == kSizeSuffixes.end()) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  size_t result = 0;
  if (!safemath::CheckMul(parsed, it->second).AssignIfValid(&result)) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  return zx::ok(result);
}

zx::result<std::optional<DdOptions>> ParseArgs(std::span<const std::string_view> args,
                                               std::ostream& out, std::ostream& err) {
  DdOptions options;
  for (std::string_view arg : args.subspan(args.empty() ? 0 : 1)) {
    if (arg == "--help") {
      PrintUsage(out);
      return zx::ok(std::nullopt);
    }
    if (ConsumePrefix(arg, "bs=")) {
      zx::result size = ParseSize(arg);
      if (size.is_error()) {
        err << std::format("Couldn't parse size string: {}\n", arg);
        PrintUsage(err);
        return size.take_error();
      }
      options.input_bs = *size;
      options.output_bs = *size;
    } else if (ConsumePrefix(arg, "count=")) {
      zx::result count = ParseSize(arg);
      if (count.is_error()) {
        err << std::format("Couldn't parse size string: {}\n", arg);
        PrintUsage(err);
        return count.take_error();
      }
      options.count = *count;
      options.use_count = true;
    } else if (ConsumePrefix(arg, "ibs=")) {
      zx::result size = ParseSize(arg);
      if (size.is_error()) {
        err << std::format("Couldn't parse size string: {}\n", arg);
        PrintUsage(err);
        return size.take_error();
      }
      options.input_bs = *size;
    } else if (ConsumePrefix(arg, "obs=")) {
      zx::result size = ParseSize(arg);
      if (size.is_error()) {
        err << std::format("Couldn't parse size string: {}\n", arg);
        PrintUsage(err);
        return size.take_error();
      }
      options.output_bs = *size;
    } else if (ConsumePrefix(arg, "seek=")) {
      zx::result seek = ParseSize(arg);
      if (seek.is_error()) {
        err << std::format("Couldn't parse size string: {}\n", arg);
        PrintUsage(err);
        return seek.take_error();
      }
      options.output_seek = *seek;
    } else if (ConsumePrefix(arg, "skip=")) {
      zx::result skip = ParseSize(arg);
      if (skip.is_error()) {
        err << std::format("Couldn't parse size string: {}\n", arg);
        PrintUsage(err);
        return skip.take_error();
      }
      options.input_skip = *skip;
    } else if (ConsumePrefix(arg, "if=")) {
      options.input = std::string(arg);
    } else if (ConsumePrefix(arg, "of=")) {
      options.output = std::string(arg);
    } else if (arg == "conv=sync") {
      err << "TODO: conv=sync and partial reads aren't supported yet\n";
      PrintUsage(err);
      return zx::error(ZX_ERR_NOT_SUPPORTED);
    } else {
      PrintUsage(err);
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
  }
  return zx::ok(std::move(options));
}

bool IsBlockPath(std::string_view path) {
  // E.g.
  //   /dev/sys/platform/00:2d/ramctl/ramdisk-0/block
  //   /block/000/fuchsia.storage.block.Block
  //   /debug_block/000/fuchsia.storage.block.Block
  return (path.starts_with("/dev") && path.ends_with("/block")) ||
         ((path.starts_with("/block") || path.starts_with("/debug_block")) &&
          path.ends_with("fuchsia.storage.block.Block"));
}

bool IsSkipBlockPath(std::string_view path) {
  // E.g. /dev/class/skip-block/000 or
  // /dev/sys/platform/raw_nand/aml-raw_nand/nand/zircon-a/skip-block
  return (path.starts_with("/dev") && path.ends_with("/skip-block")) ||
         path.starts_with("/dev/class/skip-block");
}

zx::result<> Run(std::span<const std::string_view> args, std::ostream& out, std::ostream& err) {
  zx::result parsed = ParseArgs(args, out, err);
  if (parsed.is_error()) {
    return parsed.take_error();
  }
  if (!parsed.value().has_value()) {
    return zx::ok();
  }
  DdOptions options = std::move(parsed.value().value());

  if (options.input_bs == 0 || options.output_bs == 0) {
    err << "block sizes must be greater than zero\n";
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  if (std::max(options.input_bs, options.output_bs) %
          std::min(options.input_bs, options.output_bs) !=
      0) {
    // We could implement this case if we cared to do so.
    err << "Input and output block sizes must be multiples\n";
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  const size_t buf_size = std::max(options.output_bs, options.input_bs);

  // Buffer to contain partially read data. Both `in` and `out_dev` will share this VMO, so it
  // must be declared before them to outlive any non-owning references they hold.
  fzl::OwnedVmoMapper vmo;

  if (options.input.empty()) {
    err << "Reading from stdin isn't supported.\n";
    PrintUsage(err);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  zx::result in_target = Target::Open(options.input, options.input_bs, Target::Mode::kRead, err);
  if (in_target.is_error()) {
    err << std::format("Failed to open {}: {}\n", options.input, in_target.status_string());
    return in_target.take_error();
  }
  Target in = std::move(*in_target);

  if (options.output.empty()) {
    err << "Writing to stdout isn't supported.\n";
    PrintUsage(err);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  zx::result out_target =
      Target::Open(options.output, options.output_bs, Target::Mode::kWrite, err);
  if (out_target.is_error()) {
    err << std::format("Failed to open {}: {}\n", options.output, out_target.status_string());
    return out_target.take_error();
  }
  Target out_dev = std::move(*out_target);

  if (zx_status_t status = vmo.CreateAndMap(buf_size, "buf"); status != ZX_OK) {
    err << std::format("Failed to create VMO: {}\n", zx_status_get_string(status));
    return zx::error(status);
  }
  if (zx::result status = in.SetBuffer(vmo); status.is_error()) {
    err << std::format("Failed to set buffer: {}\n", status.status_string());
    return status.take_error();
  }
  if (zx::result status = out_dev.SetBuffer(vmo); status.is_error()) {
    err << std::format("Failed to set buffer: {}\n", status.status_string());
    return status.take_error();
  }
  if (options.input_skip != 0) {
    if (zx::result status = in.Seek(options.input_skip); status.is_error()) {
      err << std::format("Failed to skip: {}\n", status.status_string());
      return status.take_error();
    }
  }
  if (options.output_seek != 0) {
    if (zx::result status = out_dev.Seek(options.output_seek); status.is_error()) {
      err << std::format("Failed to seek: {}\n", status.status_string());
      return status.take_error();
    }
  }

  size_t records_in = 0;
  size_t records_out = 0;
  const zx::time start = zx::clock::get_monotonic();
  zx::result<> result = zx::ok();

  while (true) {
    if (options.use_count) {
      if (options.count == 0) {
        break;
      }
      --options.count;
    }

    if (zx::result status = in.ReadOne(); status.is_error()) {
      if (status.status_value() != ZX_ERR_STOP) {
        err << std::format("Failed to read: {}\n", status.status_string());
        result = status.take_error();
      }
      break;
    }
    ++records_in;

    if (zx::result status = out_dev.WriteOne(); status.is_error()) {
      err << std::format("Failed to write: {}\n", status.status_string());
      result = status.take_error();
      break;
    }
    ++records_out;
  }

  const zx::time stop = zx::clock::get_monotonic();
  out << std::format("{}+0 records in\n", records_in);
  out << std::format("{}+0 records out\n", records_out);
  const size_t sum_bytes_out = records_out * buf_size;
  if (const zx::duration elapsed = stop - start; elapsed > zx::duration(0)) {
    const uint64_t bytes_per_sec = static_cast<uint64_t>(
        (static_cast<unsigned __int128>(sum_bytes_out) * zx::sec(1).get()) / elapsed.get());
    out << std::format("{} bytes copied, {} bytes/s\n", sum_bytes_out, bytes_per_sec);
  } else {
    out << std::format("{} bytes copied\n", sum_bytes_out);
  }

  return result;
}

}  // namespace dd
