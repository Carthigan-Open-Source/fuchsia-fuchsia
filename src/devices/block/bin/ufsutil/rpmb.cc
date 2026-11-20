// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/block/bin/ufsutil/rpmb.h"

#include <endian.h>
#include <getopt.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/zx/vmo.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>

#include <algorithm>
#include <format>
#include <iterator>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <vector>

#include "src/devices/block/bin/ufsutil/common.h"
#include "src/devices/block/bin/ufsutil/rpmb-frame.h"
#include "src/lib/files/directory.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"

namespace ufsutil {
namespace {

using RpmbClient = fidl::WireSyncClient<fuchsia_hardware_rpmb::Rpmb>;

constexpr uint64_t kFrameSize = fuchsia_hardware_rpmb::wire::kFrameSize;
// The UFS RPMB servers (C++ `rpmb.cc` and Rust `rpmb.rs`) accept at most 8 KiB in `tx_frames` and
// in `rx_frames`.
constexpr uint32_t kMaxFramesPerRequest = 16;
// `EmmcDeviceInfo.rpmb_size` counts 128 KiB units.
constexpr uint64_t kRpmbSizeUnit = 128 * 1024;
// RPMB addresses are 16-bit block numbers.
constexpr uint32_t kRpmbAddressCount = 1u << 16;

constexpr char kRpmbServicePath[] = "/svc/fuchsia.hardware.rpmb.Service/<instance_id>/device";
// The top-level command (`argv[2]`) grouping the RPMB commands.
constexpr char kRpmbGroup[] = "rpmb";

struct RpmbArgs {
  uint32_t start = 0;
  uint32_t count = 1;
  std::optional<std::string> file;
};

using RpmbHandler = zx::result<> (*)(const RpmbClient& client, const RpmbArgs& args,
                                     std::ostream& out, std::ostream& err);

struct RpmbCommand {
  std::string_view name;
  std::string_view description;
  std::string_view usage;
  const char* short_options;
  const struct option* long_options;
  RpmbHandler handler;
};

constexpr struct option kHelpOnlyOptions[] = {
    {.name = "help", .has_arg = no_argument, .flag = nullptr, .val = 'h'},
    {.name = nullptr, .has_arg = 0, .flag = nullptr, .val = 0},
};

constexpr struct option kReadOptions[] = {
    {.name = "help", .has_arg = no_argument, .flag = nullptr, .val = 'h'},
    {.name = "start", .has_arg = required_argument, .flag = nullptr, .val = 's'},
    {.name = "count", .has_arg = required_argument, .flag = nullptr, .val = 'n'},
    {.name = "file", .has_arg = required_argument, .flag = nullptr, .val = 'f'},
    {.name = nullptr, .has_arg = 0, .flag = nullptr, .val = 0},
};

// Builds a request frame of `type` with a fresh nonce.
RpmbFrame NewRequest(uint16_t type) {
  RpmbFrame frame{};
  frame.req_resp = htobe16(type);
  zx_cprng_draw(frame.nonce, sizeof(frame.nonce));
  return frame;
}

// Sends one request frame and receives `response_count` frames in a single `Request` call.
//
// A request carries the frames of one RPMB operation only, because the UFS drivers can send
// frames of different operations in one SECURITY PROTOCOL OUT command.
zx::result<std::vector<RpmbFrame>> Transact(const RpmbClient& client, const RpmbFrame& request,
                                            uint32_t response_count, std::ostream& err) {
  zx::vmo tx_vmo;
  if (zx_status_t status = zx::vmo::create(kFrameSize, 0, &tx_vmo); status != ZX_OK) {
    err << std::format("error: failed to create VMO: {}\n", zx_status_get_string(status));
    return zx::error(status);
  }
  if (zx_status_t status = tx_vmo.write(&request, 0, sizeof(request)); status != ZX_OK) {
    err << std::format("error: failed to write VMO: {}\n", zx_status_get_string(status));
    return zx::error(status);
  }

  const uint64_t rx_size = response_count * kFrameSize;
  zx::vmo rx_vmo;
  if (zx_status_t status = zx::vmo::create(rx_size, 0, &rx_vmo); status != ZX_OK) {
    err << std::format("error: failed to create VMO: {}\n", zx_status_get_string(status));
    return zx::error(status);
  }
  fuchsia_mem::wire::Range rx_range{.offset = 0, .size = rx_size};
  if (zx_status_t status = rx_vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &rx_range.vmo); status != ZX_OK) {
    err << std::format("error: failed to duplicate VMO: {}\n", zx_status_get_string(status));
    return zx::error(status);
  }

  fuchsia_hardware_rpmb::wire::Request rpmb_request = {};
  rpmb_request.tx_frames.vmo = std::move(tx_vmo);
  rpmb_request.tx_frames.offset = 0;
  rpmb_request.tx_frames.size = kFrameSize;
  rpmb_request.rx_frames = fidl::ObjectView<fuchsia_mem::wire::Range>::FromExternal(&rx_range);

  const fidl::WireResult result = client->Request(std::move(rpmb_request));
  if (!result.ok()) {
    err << std::format("error: RPMB request failed: {}\n", result.status_string());
    return zx::error(result.status());
  }
  if (result->is_error()) {
    err << std::format("error: RPMB request failed: {}\n",
                       zx_status_get_string(result->error_value()));
    return zx::error(result->error_value());
  }

  std::vector<RpmbFrame> response(response_count);
  if (zx_status_t status = rx_vmo.read(response.data(), 0, rx_size); status != ZX_OK) {
    err << std::format("error: failed to read VMO: {}\n", zx_status_get_string(status));
    return zx::error(status);
  }
  return zx::ok(std::move(response));
}

zx::result<> CheckResponse(const RpmbFrame& request, const RpmbFrame& response,
                           uint16_t expected_type, std::string_view operation, std::ostream& err) {
  const uint16_t type = be16toh(response.req_resp);
  if (type != expected_type) {
    err << std::format("error: unexpected RPMB response type 0x{:04X} for {} (expected 0x{:04X})\n",
                       type, operation, expected_type);
    return zx::error(ZX_ERR_IO_DATA_INTEGRITY);
  }
  const uint16_t result = RpmbOperationResult(be16toh(response.result));
  if (result != static_cast<uint16_t>(RpmbResult::kOk)) {
    err << std::format("error: RPMB {} failed: {} (result 0x{:04X})\n", operation,
                       RpmbResultString(result), result);
    return zx::error(ZX_ERR_IO);
  }
  if (!std::ranges::equal(request.nonce, response.nonce)) {
    err << std::format("error: RPMB {} response nonce does not match the request\n", operation);
    return zx::error(ZX_ERR_IO_DATA_INTEGRITY);
  }
  return zx::ok();
}

// Checks the frames of an authenticated data read response.
//
// Every frame of a successful response carries the nonce, the address and the block count of the
// request, and the last frame carries the result. After a response shorter than requested, the
// rest of `response` can hold frames of earlier requests, so a failed result is reported only from
// a frame that carries the request nonce.
zx::result<> CheckReadResponse(const RpmbFrame& request, std::span<const RpmbFrame> response,
                               std::ostream& err) {
  constexpr std::string_view kOperation = "authenticated data read";
  const auto from_request = [&request](const RpmbFrame& frame) {
    return std::ranges::equal(request.nonce, frame.nonce);
  };
  const auto operation_result = [](const RpmbFrame& frame) {
    return RpmbOperationResult(be16toh(frame.result));
  };
  constexpr uint16_t kOk = static_cast<uint16_t>(RpmbResult::kOk);

  const bool nonces_match = std::ranges::all_of(response, from_request);
  const uint16_t type = be16toh(response.back().req_resp);
  if (nonces_match && type == kRpmbAuthenticatedDataReadResponse &&
      operation_result(response.back()) == kOk) {
    auto other = std::ranges::find_if(response, [&request](const RpmbFrame& frame) {
      return frame.address != request.address || frame.block_count != request.block_count;
    });
    if (other == response.end()) {
      return zx::ok();
    }
    err << std::format(
        "error: RPMB {} response is for {} blocks at address 0x{:04X} (requested {} at 0x{:04X})\n",
        kOperation, be16toh(other->block_count), be16toh(other->address),
        be16toh(request.block_count), be16toh(request.address));
    return zx::error(ZX_ERR_IO_DATA_INTEGRITY);
  }

  auto failed = std::ranges::find_if(response, [&](const RpmbFrame& frame) {
    return from_request(frame) && operation_result(frame) != kOk;
  });
  if (failed != response.end()) {
    const uint16_t result = operation_result(*failed);
    err << std::format("error: RPMB {} failed: {} (result 0x{:04X})\n", kOperation,
                       RpmbResultString(result), result);
    return zx::error(ZX_ERR_IO);
  }
  if (!nonces_match) {
    err << std::format("error: RPMB {} response nonce does not match the request\n", kOperation);
    return zx::error(ZX_ERR_IO_DATA_INTEGRITY);
  }
  err << std::format("error: unexpected RPMB response type 0x{:04X} for {} (expected 0x{:04X})\n",
                     type, kOperation, kRpmbAuthenticatedDataReadResponse);
  return zx::error(ZX_ERR_IO_DATA_INTEGRITY);
}

zx::result<fuchsia_hardware_rpmb::wire::EmmcDeviceInfo> GetEmmcInfo(const RpmbClient& client,
                                                                    std::ostream& err) {
  const fidl::WireResult result = client->GetDeviceInfo();
  if (!result.ok()) {
    err << std::format("error: failed to get RPMB device info: {}\n", result.status_string());
    return zx::error(result.status());
  }
  // The UFS drivers report the RPMB unit in the eMMC variant.
  const fuchsia_hardware_rpmb::wire::DeviceInfo& info = result.value().info;
  if (!info.is_emmc_info()) {
    err << "error: unsupported RPMB device info\n";
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  return zx::ok(info.emmc_info());
}

// Returns the number of frames to request per authenticated data read.
uint32_t FramesPerRead(const fuchsia_hardware_rpmb::wire::EmmcDeviceInfo& info) {
  return std::clamp<uint32_t>(info.reliable_write_sector_count, 1, kMaxFramesPerRequest);
}

zx::result<RpmbFrame> ReadWriteCounter(const RpmbClient& client, std::ostream& err) {
  const RpmbFrame request = NewRequest(kRpmbWriteCounterReadRequest);
  zx::result<std::vector<RpmbFrame>> response = Transact(client, request, 1, err);
  if (response.is_error()) {
    return response.take_error();
  }
  if (zx::result<> status = CheckResponse(request, response->front(), kRpmbWriteCounterReadResponse,
                                          "write counter read", err);
      status.is_error()) {
    return status.take_error();
  }
  return zx::ok(response->front());
}

zx::result<std::vector<uint8_t>> ReadData(const RpmbClient& client, uint16_t address,
                                          uint32_t block_count, uint32_t frames_per_read,
                                          std::ostream& err) {
  std::vector<uint8_t> data;
  data.reserve(block_count * sizeof(RpmbFrame::data));
  for (uint32_t done = 0; done < block_count;) {
    const uint32_t count = std::min(block_count - done, frames_per_read);
    RpmbFrame request = NewRequest(kRpmbAuthenticatedDataReadRequest);
    request.address = htobe16(static_cast<uint16_t>(address + done));
    request.block_count = htobe16(static_cast<uint16_t>(count));

    zx::result<std::vector<RpmbFrame>> response = Transact(client, request, count, err);
    if (response.is_error()) {
      return response.take_error();
    }
    if (zx::result<> status = CheckReadResponse(request, *response, err); status.is_error()) {
      return status.take_error();
    }
    for (const RpmbFrame& frame : *response) {
      data.insert(data.end(), std::begin(frame.data), std::end(frame.data));
    }
    done += count;
  }
  return zx::ok(std::move(data));
}

zx::result<> HandleRpmbInfo(const RpmbClient& client, const RpmbArgs& args, std::ostream& out,
                            std::ostream& err) {
  zx::result<fuchsia_hardware_rpmb::wire::EmmcDeviceInfo> info = GetEmmcInfo(client, err);
  if (info.is_error()) {
    return info.take_error();
  }
  out << std::format("RPMB size                  : {} KiB\n",
                     info->rpmb_size * kRpmbSizeUnit / 1024);
  out << std::format("Reliable write sector count: {}\n", info->reliable_write_sector_count);
  out << std::format("Frames per read request    : {}\n", FramesPerRead(*info));
  out << "CID                        : ";
  if (std::ranges::all_of(info->cid, [](uint8_t byte) { return byte == 0; })) {
    out << "not reported";
  } else {
    for (uint8_t byte : info->cid) {
      out << std::format("{:02X}", byte);
    }
  }
  out << "\n";
  return zx::ok();
}

zx::result<> HandleRpmbCounter(const RpmbClient& client, const RpmbArgs& args, std::ostream& out,
                               std::ostream& err) {
  zx::result<RpmbFrame> response = ReadWriteCounter(client, err);
  if (response.is_error()) {
    return response.take_error();
  }
  out << std::format("Write counter: {}\n", be32toh(response->write_counter));
  if (be16toh(response->result) & kRpmbResultWriteCounterExpired) {
    out << "The write counter has expired; the device rejects further authenticated writes.\n";
  }
  out << "MAC not verified\n";
  return zx::ok();
}

zx::result<> HandleRpmbRead(const RpmbClient& client, const RpmbArgs& args, std::ostream& out,
                            std::ostream& err) {
  if (!args.file.has_value()) {
    err << "error: missing required option -f/--file\n";
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  if (args.count == 0) {
    err << "error: --count must be at least 1\n";
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  if (args.start >= kRpmbAddressCount || args.count > kRpmbAddressCount - args.start) {
    err << std::format("error: blocks {}..{} are outside the RPMB address range\n", args.start,
                       uint64_t{args.start} + args.count - 1);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  // Fail before reading anything from the device.
  const std::string dir = files::GetDirectoryName(files::AbsolutePath(*args.file));
  if (!files::IsDirectory(dir)) {
    err << std::format("error: output directory {} does not exist\n", dir);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  zx::result<fuchsia_hardware_rpmb::wire::EmmcDeviceInfo> info = GetEmmcInfo(client, err);
  if (info.is_error()) {
    return info.take_error();
  }
  zx::result<std::vector<uint8_t>> data =
      ReadData(client, static_cast<uint16_t>(args.start), args.count, FramesPerRead(*info), err);
  if (data.is_error()) {
    return data.take_error();
  }
  if (!files::WriteFile(*args.file, reinterpret_cast<const char*>(data->data()),
                        static_cast<ssize_t>(data->size()))) {
    err << std::format("error: failed to write {}\n", *args.file);
    return zx::error(ZX_ERR_IO);
  }
  out << std::format("Read {} blocks ({} bytes) from address 0x{:04X} to {}\n", args.count,
                     data->size(), args.start, *args.file);
  out << "MAC not verified\n";
  return zx::ok();
}

constexpr RpmbCommand kRpmbCommands[] = {
    {
        .name = "info",
        .description = "Show the RPMB size and transfer limits reported by the driver.\n",
        .usage = "Usage: ufsutil <rpmb-device> rpmb info\n",
        .short_options = "h",
        .long_options = kHelpOnlyOptions,
        .handler = HandleRpmbInfo,
    },
    {
        .name = "counter",
        .description = "Read the RPMB write counter.\n",
        .usage = "Usage: ufsutil <rpmb-device> rpmb counter\n",
        .short_options = "h",
        .long_options = kHelpOnlyOptions,
        .handler = HandleRpmbCounter,
    },
    {
        .name = "read",
        .description = "Read authenticated data blocks of RPMB region 0 into a file.\n",
        .usage = "Usage: ufsutil <rpmb-device> rpmb read [options]\n"
                 "options:\n"
                 "  [--start=<ADDR>, -s <ADDR>]            First 256-byte block (default = 0)\n"
                 "  [--count=<NUM>, -n <NUM>]              Number of blocks (default = 1)\n"
                 "  [--file=<FILE_PATH>, -f <FILE_PATH>]   Output file (required)\n",
        .short_options = "hs:n:f:",
        .long_options = kReadOptions,
        .handler = HandleRpmbRead,
    },
};

const RpmbCommand* FindRpmbCommand(std::string_view name) {
  auto it = std::ranges::find(kRpmbCommands, name, &RpmbCommand::name);
  return it == std::end(kRpmbCommands) ? nullptr : &*it;
}

// Returns the parsed arguments, or `std::nullopt` if only the help message was requested.
zx::result<std::optional<RpmbArgs>> ParseRpmbArgs(const RpmbCommand& command, int argc, char** argv,
                                                  std::ostream& out, std::ostream& err) {
  RpmbArgs args;
  // Parse the arguments of the subcommand as a command line of their own. getopt_long resets its
  // short-option cursor only when optind is 0 (zircon musl getopt.c), so assigning an absolute
  // index would inherit a cursor that an earlier call in this process left mid-cluster.
  const int sub_argc = argc - 3;
  char** const sub_argv = argv + 3;
  opterr = 0;
  optind = 0;
  int opt;
  while ((opt = getopt_long(sub_argc, sub_argv, command.short_options, command.long_options,
                            nullptr)) != -1) {
    switch (opt) {
      case 'h':
        out << command.description << "\n" << command.usage;
        return zx::ok(std::nullopt);
      case 's':
      case 'n': {
        std::optional<uint32_t> value = ParseStrToUint32(optarg);
        if (!value) {
          err << std::format("error: invalid argument for -{:c}\n", static_cast<char>(opt));
          return zx::error(ZX_ERR_INVALID_ARGS);
        }
        (opt == 's' ? args.start : args.count) = *value;
        break;
      }
      case 'f':
        args.file = optarg;
        break;
      default:
        err << std::format("error: invalid or incomplete option for '{}'\n", command.name);
        out << command.description << "\n" << command.usage;
        return zx::error(ZX_ERR_INVALID_ARGS);
    }
  }
  // getopt_long permutes the arguments, so options can leave the non-option arguments that came
  // before them behind in the slice. RPMB commands take no positional arguments.
  if (optind < sub_argc) {
    err << std::format("error: unexpected argument '{}'\n", sub_argv[optind]);
    out << command.description << "\n" << command.usage;
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  return zx::ok(std::move(args));
}

}  // namespace

bool IsRpmbCommand(std::string_view command) { return command == kRpmbGroup; }

void PrintRpmbUsage(std::ostream& out) {
  out << std::format("\nRPMB commands (<device> is an RPMB service endpoint, e.g., {}):\n",
                     kRpmbServicePath);
  for (const RpmbCommand& command : kRpmbCommands) {
    const std::string usage = std::format("ufsutil <rpmb-device> rpmb {}", command.name);
    out << std::format("  {:<40}  {}", usage, command.description);
  }
}

zx::result<> RunRpmb(fidl::WireSyncClient<fuchsia_hardware_rpmb::Rpmb> client, int argc,
                     char** argv, std::ostream& out, std::ostream& err) {
  const RpmbCommand* command = nullptr;
  if (argc >= 4 && std::string_view(argv[2]) == kRpmbGroup) {
    command = FindRpmbCommand(argv[3]);
  }
  if (command == nullptr) {
    err << "error: missing or unknown RPMB command\n";
    PrintRpmbUsage(out);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  zx::result<std::optional<RpmbArgs>> args = ParseRpmbArgs(*command, argc, argv, out, err);
  if (args.is_error()) {
    return args.take_error();
  }
  const std::optional<RpmbArgs>& parsed = args.value();
  if (!parsed.has_value()) {
    return zx::ok();
  }

  zx::result<> status = command->handler(client, *parsed, out, err);
  if (status.status_value() == ZX_ERR_PEER_CLOSED) {
    err << std::format("hint: RPMB commands take an RPMB service endpoint, e.g., {}\n",
                       kRpmbServicePath);
  }
  return status;
}

zx::result<fidl::WireSyncClient<fuchsia_hardware_rpmb::Rpmb>> OpenRpmbDevice(const char* path) {
  zx::result result = component::Connect<fuchsia_hardware_rpmb::Rpmb>(path);
  if (result.is_error()) {
    return result.take_error();
  }
  return zx::ok(fidl::WireSyncClient(std::move(result.value())));
}

}  // namespace ufsutil
