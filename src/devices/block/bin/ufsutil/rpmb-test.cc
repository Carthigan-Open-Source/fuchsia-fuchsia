// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/block/bin/ufsutil/rpmb.h"

#include <endian.h>
#include <fidl/fuchsia.hardware.rpmb/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/zx/vmo.h>

#include <algorithm>
#include <array>
#include <cstdint>
#include <cstring>
#include <initializer_list>
#include <optional>
#include <span>
#include <sstream>
#include <string>
#include <string_view>
#include <vector>

#include <zxtest/zxtest.h>

#include "src/devices/block/bin/ufsutil/rpmb-frame.h"
#include "src/devices/block/bin/ufsutil/ufsutil.h"
#include "src/lib/files/file.h"
#include "src/lib/files/scoped_temp_dir.h"

namespace ufsutil {
namespace {

constexpr uint64_t kFrameSize = fuchsia_hardware_rpmb::wire::kFrameSize;
// Both UFS RPMB servers reject tx or rx buffers larger than 16 frames.
constexpr size_t kMaxTransferFrames = 16;
constexpr uint64_t kMaxTransferSize = kMaxTransferFrames * kFrameSize;
// Both UFS RPMB servers send at most two frames per SECURITY PROTOCOL OUT command.
constexpr size_t kMaxFramesPerOut = 2;
constexpr size_t kBlockCount = 64;
constexpr size_t kBlockSize = sizeof(RpmbFrame::data);

// The number of frames the device returns for a failed authenticated data read.
enum class ErrorFrames {
  kOne,
  kRequested,
};

// What the driver does when SECURITY PROTOCOL IN returns fewer frames than `rx_frames` holds.
enum class ShortResponse {
  // C++ `rpmb.cc`: copies its shared DMA buffer as is, so the rest of `rx_frames` holds frames of
  // earlier commands.
  kStaleFrames,
  // Rust `rpmb.rs`: fails the request with ZX_ERR_IO on the residual.
  kIoError,
};

// A SECURITY PROTOCOL command that reached the fake device.
struct SecurityCommand {
  bool out;
  size_t frames;

  bool operator==(const SecurityCommand&) const = default;
};

constexpr SecurityCommand Out(size_t frames) { return {.out = true, .frames = frames}; }
constexpr SecurityCommand In(size_t frames) { return {.out = false, .frames = frames}; }

uint8_t BlockByte(size_t block, size_t offset) { return static_cast<uint8_t>(block * 7 + offset); }

std::string FileContents(const char* path) {
  std::string contents;
  files::ReadFileToString(path, &contents);
  return contents;
}

// Serves `fuchsia.hardware.rpmb/Rpmb` like a UFS driver in front of an RPMB well-known LU. The
// server splits requests into SECURITY PROTOCOL commands the way the drivers do and moves frames
// through one buffer shared by all commands, and the device model answers each command, so tests
// observe what a real device would receive.
class FakeRpmb : public fidl::WireServer<fuchsia_hardware_rpmb::Rpmb> {
 public:
  FakeRpmb() {
    for (size_t block = 0; block < kBlockCount; ++block) {
      for (size_t offset = 0; offset < kBlockSize; ++offset) {
        blocks_[block][offset] = BlockByte(block, offset);
      }
    }
  }

  void GetDeviceInfo(GetDeviceInfoCompleter::Sync& completer) override {
    fuchsia_hardware_rpmb::wire::EmmcDeviceInfo info{
        .cid = cid,
        .rpmb_size = rpmb_size,
        .reliable_write_sector_count = reliable_write_sector_count,
    };
    completer.Reply(fuchsia_hardware_rpmb::wire::DeviceInfo::WithEmmcInfo(
        fidl::ObjectView<fuchsia_hardware_rpmb::wire::EmmcDeviceInfo>::FromExternal(&info)));
  }

  void Request(RequestRequestView request, RequestCompleter::Sync& completer) override {
    if (request_error != ZX_OK) {
      completer.ReplyError(request_error);
      return;
    }
    const fuchsia_mem::wire::Range& tx = request->request.tx_frames;
    if (tx.size < kFrameSize || tx.size % kFrameSize != 0) {
      completer.ReplyError(ZX_ERR_INVALID_ARGS);
      return;
    }
    if (tx.size > kMaxTransferSize) {
      completer.ReplyError(ZX_ERR_OUT_OF_RANGE);
      return;
    }
    const fuchsia_mem::wire::Range* rx =
        request->request.rx_frames && request->request.rx_frames->size > 0
            ? request->request.rx_frames.get()
            : nullptr;
    if (rx != nullptr && rx->size % kFrameSize != 0) {
      completer.ReplyError(ZX_ERR_INVALID_ARGS);
      return;
    }
    if (rx != nullptr && rx->size > kMaxTransferSize) {
      completer.ReplyError(ZX_ERR_OUT_OF_RANGE);
      return;
    }

    const size_t tx_count = tx.size / kFrameSize;
    for (size_t sent = 0; sent < tx_count; sent += kMaxFramesPerOut) {
      const size_t count = std::min(kMaxFramesPerOut, tx_count - sent);
      ASSERT_OK(tx.vmo.read(buffer_.data(), tx.offset + sent * kFrameSize, count * kFrameSize));
      SecurityProtocolOut(std::span(buffer_).first(count));
    }

    if (rx != nullptr) {
      if (zx::result<> status = SecurityProtocolIn(rx->size / kFrameSize); status.is_error()) {
        completer.ReplyError(status.error_value());
        return;
      }
      ASSERT_OK(rx->vmo.write(buffer_.data(), rx->offset, rx->size));
    }
    completer.ReplySuccess();
  }

  fidl::Array<uint8_t, 16> cid{};
  uint8_t rpmb_size = 4;
  uint8_t reliable_write_sector_count = 2;
  bool key_programmed = true;
  uint32_t write_counter = 0;
  uint16_t extra_result_bits = 0;
  bool corrupt_nonce = false;
  bool corrupt_response_type = false;
  // The frames of an authenticated data read response carry the address after the requested one.
  bool corrupt_read_address = false;
  ErrorFrames error_frames = ErrorFrames::kOne;
  ShortResponse short_response = ShortResponse::kStaleFrames;
  // A response frame the device leaves unwritten in the shared buffer.
  std::optional<size_t> unwritten_frame;
  zx_status_t request_error = ZX_OK;

  std::vector<SecurityCommand> commands;
  // Set when SECURITY PROTOCOL IN asked for a different number of frames than the device prepared.
  bool response_size_mismatch = false;

 private:
  void SecurityProtocolOut(std::span<const RpmbFrame> frames) {
    commands.push_back(Out(frames.size()));
    const RpmbFrame& request = frames[0];
    const uint16_t type = be16toh(request.req_resp);
    pending_.clear();
    switch (type) {
      case kRpmbWriteCounterReadRequest:
        if (frames.size() == 1) {
          RpmbFrame& response =
              pending_.emplace_back(Response(request, kRpmbWriteCounterReadResponse, KeyResult()));
          response.write_counter = htobe32(write_counter);
        }
        break;
      case kRpmbAuthenticatedDataReadRequest: {
        if (frames.size() != 1) {
          break;
        }
        const uint16_t address = be16toh(request.address);
        const uint16_t count = be16toh(request.block_count);
        RpmbResult result = KeyResult();
        if (result == RpmbResult::kOk && count == 0) {
          result = RpmbResult::kGeneralFailure;
        } else if (result == RpmbResult::kOk && size_t{address} + count > kBlockCount) {
          result = RpmbResult::kAddressFailure;
        }
        const size_t frame_count =
            result == RpmbResult::kOk || error_frames == ErrorFrames::kRequested
                ? std::max<size_t>(count, 1)
                : 1;
        for (size_t i = 0; i < frame_count; ++i) {
          RpmbFrame& response =
              pending_.emplace_back(Response(request, kRpmbAuthenticatedDataReadResponse, result));
          if (result == RpmbResult::kOk) {
            std::ranges::copy(blocks_[address + i], response.data);
          }
          if (corrupt_read_address) {
            response.address = htobe16(static_cast<uint16_t>(address + 1));
          }
        }
        break;
      }
      default:
        break;
    }
  }

  zx::result<> SecurityProtocolIn(size_t count) {
    commands.push_back(In(count));
    response_size_mismatch |= count != pending_.size();
    if (pending_.size() < count && short_response == ShortResponse::kIoError) {
      return zx::error(ZX_ERR_IO);
    }
    for (size_t i = 0; i < std::min(count, pending_.size()); ++i) {
      if (i != unwritten_frame) {
        buffer_[i] = pending_[i];
      }
    }
    return zx::ok();
  }

  RpmbResult KeyResult() const {
    return key_programmed ? RpmbResult::kOk : RpmbResult::kKeyNotProgrammed;
  }

  RpmbFrame Response(const RpmbFrame& request, uint16_t type, RpmbResult result) const {
    RpmbFrame response{};
    std::ranges::copy(request.nonce, response.nonce);
    if (corrupt_nonce) {
      response.nonce[0] ^= 0xff;
    }
    response.address = request.address;
    response.block_count = request.block_count;
    response.result =
        htobe16(static_cast<uint16_t>(static_cast<uint16_t>(result) | extra_result_bits));
    response.req_resp = htobe16(corrupt_response_type ? static_cast<uint16_t>(type + 1) : type);
    return response;
  }

  std::array<std::array<uint8_t, kBlockSize>, kBlockCount> blocks_;
  std::vector<RpmbFrame> pending_;
  // The DMA buffer that the C++ driver shares between all SECURITY PROTOCOL commands.
  std::array<RpmbFrame, kMaxTransferFrames> buffer_{};
};

class RpmbTest : public zxtest::Test {
 public:
  RpmbTest() : loop_(&kAsyncLoopConfigNeverAttachToThread) {}

  void SetUp() override { ASSERT_OK(loop_.StartThread("rpmb-test-loop")); }

  void TearDown() override { loop_.Shutdown(); }

  // Runs `RunRpmb` with `args` against `fake_` and returns the standard output on success.
  zx::result<std::string> RunCommand(std::initializer_list<const char*> args) {
    auto endpoints = fidl::Endpoints<fuchsia_hardware_rpmb::Rpmb>::Create();
    fidl::BindServer(loop_.dispatcher(), std::move(endpoints.server), &fake_);
    return RunWithClient(std::move(endpoints.client), args);
  }

  zx::result<std::string> RunWithClient(fidl::ClientEnd<fuchsia_hardware_rpmb::Rpmb> client,
                                        std::initializer_list<const char*> args) {
    std::ostringstream out;
    err_.str("");
    std::vector<char*> argv;
    for (const char* arg : args) {
      argv.push_back(const_cast<char*>(arg));
    }
    argv.push_back(nullptr);
    zx::result<> status = RunRpmb(fidl::WireSyncClient(std::move(client)),
                                  static_cast<int>(args.size()), argv.data(), out, err_);
    if (status.is_error()) {
      return status.take_error();
    }
    return zx::ok(out.str());
  }

  bool ErrorContains(std::string_view text) const {
    return err_.str().find(text) != std::string::npos;
  }

  // Returns a path under this test's temporary directory.
  std::string OutPath(const std::string& name) { return temp_dir_.path() + "/" + name; }

  files::ScopedTempDir temp_dir_;
  FakeRpmb fake_;
  std::ostringstream err_;
  async::Loop loop_;
};

constexpr char kRpmbPath[] = "/svc/fuchsia.hardware.rpmb.Service/0/device";

TEST(RpmbCommandTest, IsRpmbCommand) {
  EXPECT_TRUE(IsRpmbCommand("rpmb"));
  EXPECT_FALSE(IsRpmbCommand("rpmb-info"));
  EXPECT_FALSE(IsRpmbCommand("info"));
  EXPECT_FALSE(IsRpmbCommand("read-desc"));
}

TEST(RpmbCommandTest, TopLevelUsageListsRpmbCommands) {
  std::ostringstream out;
  Initialize();
  PrintUsage(out);
  EXPECT_NE(std::string::npos, out.str().find("rpmb counter"));
  EXPECT_NE(std::string::npos, out.str().find("fuchsia.hardware.rpmb.Service"));
}

TEST_F(RpmbTest, Help) {
  zx::result<std::string> output = RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "--help"});
  ASSERT_OK(output);
  EXPECT_NE(std::string::npos, output->find("Usage: ufsutil <rpmb-device> rpmb read"));
  EXPECT_TRUE(fake_.commands.empty());
}

TEST_F(RpmbTest, UnknownOption) {
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "counter", "--bogus"}),
                ZX_ERR_INVALID_ARGS);
}

TEST_F(RpmbTest, MissingOrUnknownCommand) {
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb"}), ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "bogus"}), ZX_ERR_INVALID_ARGS);
  EXPECT_TRUE(ErrorContains("missing or unknown RPMB command"));
  EXPECT_TRUE(fake_.commands.empty());
}

// getopt_long permutes non-option arguments behind the options it parses. A command that takes no
// positional arguments must reject them instead of silently using the defaults.
TEST_F(RpmbTest, RejectsPositionalArguments) {
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "4", "8", "-f",
                            OutPath("rpmb-read.bin").c_str()}),
                ZX_ERR_INVALID_ARGS);
  EXPECT_TRUE(ErrorContains("unexpected argument '4'"));
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "info", "extra"}), ZX_ERR_INVALID_ARGS);
  EXPECT_TRUE(ErrorContains("unexpected argument 'extra'"));
  EXPECT_TRUE(fake_.commands.empty());
}

// zircon musl resets its short-option cluster cursor only when optind is 0. A call that returns
// from the middle of a cluster must not shift the options of the next call.
TEST_F(RpmbTest, ParsesOptionsAfterHelpInCluster) {
  ASSERT_OK(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-hf"}));
  ASSERT_OK(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-s", "3", "-n", "1", "-f",
                        OutPath("rpmb-read.bin").c_str()}));
  std::vector<uint8_t> data;
  ASSERT_TRUE(files::ReadFileToVector(OutPath("rpmb-read.bin"), &data));
  ASSERT_EQ(kBlockSize, data.size());
  EXPECT_EQ(BlockByte(3, 0), data[0]);
}

TEST_F(RpmbTest, NonRpmbCommand) {
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "read-desc"}), ZX_ERR_INVALID_ARGS);
  EXPECT_TRUE(fake_.commands.empty());
}

TEST_F(RpmbTest, Info) {
  fake_.rpmb_size = 4;
  fake_.reliable_write_sector_count = 4;
  zx::result<std::string> output = RunCommand({"ufsutil", kRpmbPath, "rpmb", "info"});
  ASSERT_OK(output);
  EXPECT_NE(std::string::npos, output->find("RPMB size                  : 512 KiB"));
  EXPECT_NE(std::string::npos, output->find("Reliable write sector count: 4"));
  EXPECT_NE(std::string::npos, output->find("Frames per read request    : 4"));
  EXPECT_NE(std::string::npos, output->find("CID                        : not reported"));
  EXPECT_TRUE(fake_.commands.empty());
}

// The C++ driver reports bRPMB_ReadWriteSize unbounded, but both drivers accept at most 16 frames
// per request.
TEST_F(RpmbTest, InfoBoundsFramesPerRead) {
  fake_.reliable_write_sector_count = 64;
  zx::result<std::string> output = RunCommand({"ufsutil", kRpmbPath, "rpmb", "info"});
  ASSERT_OK(output);
  EXPECT_NE(std::string::npos, output->find("Reliable write sector count: 64"));
  EXPECT_NE(std::string::npos, output->find("Frames per read request    : 16"));
}

TEST_F(RpmbTest, Counter) {
  fake_.write_counter = 0x1234;
  zx::result<std::string> output = RunCommand({"ufsutil", kRpmbPath, "rpmb", "counter"});
  ASSERT_OK(output);
  EXPECT_NE(std::string::npos, output->find("Write counter: 4660"));
  EXPECT_NE(std::string::npos, output->find("MAC not verified"));
  EXPECT_EQ(fake_.commands, (std::vector{Out(1), In(1)}));
  EXPECT_FALSE(fake_.response_size_mismatch);
}

TEST_F(RpmbTest, CounterExpired) {
  fake_.write_counter = 0xffffffff;
  fake_.extra_result_bits = kRpmbResultWriteCounterExpired;
  zx::result<std::string> output = RunCommand({"ufsutil", kRpmbPath, "rpmb", "counter"});
  ASSERT_OK(output);
  EXPECT_NE(std::string::npos, output->find("Write counter: 4294967295"));
  EXPECT_NE(std::string::npos, output->find("expired"));
}

TEST_F(RpmbTest, CounterKeyNotProgrammed) {
  fake_.key_programmed = false;
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "counter"}), ZX_ERR_IO);
  EXPECT_TRUE(ErrorContains("authentication key not yet programmed"));
}

TEST_F(RpmbTest, CounterRejectsWrongNonce) {
  fake_.corrupt_nonce = true;
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "counter"}), ZX_ERR_IO_DATA_INTEGRITY);
  EXPECT_TRUE(ErrorContains("nonce"));
}

TEST_F(RpmbTest, CounterRejectsWrongResponseType) {
  fake_.corrupt_response_type = true;
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "counter"}), ZX_ERR_IO_DATA_INTEGRITY);
  EXPECT_TRUE(ErrorContains("response type"));
}

TEST_F(RpmbTest, DriverError) {
  fake_.request_error = ZX_ERR_IO;
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "counter"}), ZX_ERR_IO);
}

TEST_F(RpmbTest, ClosedConnectionSuggestsRpmbPath) {
  auto [client, server] = fidl::Endpoints<fuchsia_hardware_rpmb::Rpmb>::Create();
  server.TakeChannel().reset();
  EXPECT_STATUS(
      RunWithClient(std::move(client),
                    {"ufsutil", "/svc/fuchsia.hardware.ufs.Service/0/device", "rpmb", "info"}),
      ZX_ERR_PEER_CLOSED);
  EXPECT_TRUE(ErrorContains("/svc/fuchsia.hardware.rpmb.Service/<instance_id>/device"));
}

TEST_F(RpmbTest, Read) {
  fake_.reliable_write_sector_count = 2;
  const std::string file = OutPath("rpmb-read.bin");
  zx::result<std::string> output = RunCommand(
      {"ufsutil", kRpmbPath, "rpmb", "read", "--start", "3", "--count", "5", "-f", file.c_str()});
  ASSERT_OK(output);
  EXPECT_NE(std::string::npos, output->find("MAC not verified"));

  std::vector<uint8_t> data;
  ASSERT_TRUE(files::ReadFileToVector(file, &data));
  ASSERT_EQ(5 * kBlockSize, data.size());
  for (size_t i = 0; i < data.size(); ++i) {
    ASSERT_EQ(BlockByte(3 + i / kBlockSize, i % kBlockSize), data[i], "byte %zu", i);
  }
  // Each read request asks for at most reliable_write_sector_count frames.
  EXPECT_EQ(fake_.commands, (std::vector{Out(1), In(2), Out(1), In(2), Out(1), In(1)}));
  EXPECT_FALSE(fake_.response_size_mismatch);
}

TEST_F(RpmbTest, ReadSplitsAtSixteenFrames) {
  fake_.reliable_write_sector_count = 64;
  zx::result<std::string> output = RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-s", "0",
                                               "-n", "20", "-f", OutPath("rpmb-read.bin").c_str()});
  ASSERT_OK(output);

  std::vector<uint8_t> data;
  ASSERT_TRUE(files::ReadFileToVector(OutPath("rpmb-read.bin").c_str(), &data));
  ASSERT_EQ(20 * kBlockSize, data.size());
  for (size_t i = 0; i < data.size(); ++i) {
    ASSERT_EQ(BlockByte(i / kBlockSize, i % kBlockSize), data[i], "byte %zu", i);
  }
  EXPECT_EQ(fake_.commands, (std::vector{Out(1), In(16), Out(1), In(4)}));
  EXPECT_FALSE(fake_.response_size_mismatch);
}

TEST_F(RpmbTest, ReadDefaultsToOneBlockAtAddressZero) {
  ASSERT_OK(
      RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-f", OutPath("rpmb-read.bin").c_str()}));
  std::vector<uint8_t> data;
  ASSERT_TRUE(files::ReadFileToVector(OutPath("rpmb-read.bin").c_str(), &data));
  ASSERT_EQ(kBlockSize, data.size());
  EXPECT_EQ(BlockByte(0, 1), data[1]);
}

TEST_F(RpmbTest, ReadRequiresFile) {
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-n", "1"}), ZX_ERR_INVALID_ARGS);
  EXPECT_TRUE(fake_.commands.empty());
}

TEST_F(RpmbTest, ReadChecksOutputDirectoryFirst) {
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-f",
                            OutPath("missing-dir/out.bin").c_str()}),
                ZX_ERR_INVALID_ARGS);
  EXPECT_TRUE(fake_.commands.empty());
}

TEST_F(RpmbTest, ReadRejectsRangePastLastAddress) {
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-s", "0xffff", "-n", "2", "-f",
                            OutPath("rpmb-read.bin").c_str()}),
                ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-s", "0x10000", "-f",
                            OutPath("rpmb-read.bin").c_str()}),
                ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-n", "0", "-f",
                            OutPath("rpmb-read.bin").c_str()}),
                ZX_ERR_INVALID_ARGS);
  EXPECT_TRUE(fake_.commands.empty());
}

// The device returns one error frame, and the rest of `rx_frames` holds a frame of the previous
// read (type 0x0400, result OK, another nonce).
TEST_F(RpmbTest, ReadReportsDeviceResultInOneFrame) {
  ASSERT_OK(RunCommand(
      {"ufsutil", kRpmbPath, "rpmb", "read", "-n", "2", "-f", OutPath("rpmb-read.bin").c_str()}));
  ASSERT_TRUE(files::WriteFile(OutPath("rpmb-untouched.bin").c_str(), "old", 3));
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-s", "63", "-n", "2", "-f",
                            OutPath("rpmb-untouched.bin").c_str()}),
                ZX_ERR_IO);
  EXPECT_TRUE(ErrorContains("RPMB authenticated data read failed: address failure"));
  EXPECT_EQ("old", FileContents(OutPath("rpmb-untouched.bin").c_str()));
}

TEST_F(RpmbTest, ReadReportsDeviceResultInRequestedFrames) {
  fake_.error_frames = ErrorFrames::kRequested;
  ASSERT_TRUE(files::WriteFile(OutPath("rpmb-untouched.bin").c_str(), "old", 3));
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-s", "63", "-n", "2", "-f",
                            OutPath("rpmb-untouched.bin").c_str()}),
                ZX_ERR_IO);
  EXPECT_TRUE(ErrorContains("RPMB authenticated data read failed: address failure"));
  EXPECT_EQ("old", FileContents(OutPath("rpmb-untouched.bin").c_str()));
  EXPECT_FALSE(fake_.response_size_mismatch);
}

// The Rust driver fails the request when the device returns fewer frames than requested, so the
// device result does not reach the client.
TEST_F(RpmbTest, ReadFailsWhenDriverRejectsShortResponse) {
  fake_.short_response = ShortResponse::kIoError;
  ASSERT_TRUE(files::WriteFile(OutPath("rpmb-untouched.bin").c_str(), "old", 3));
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-s", "63", "-n", "2", "-f",
                            OutPath("rpmb-untouched.bin").c_str()}),
                ZX_ERR_IO);
  EXPECT_EQ("old", FileContents(OutPath("rpmb-untouched.bin").c_str()));
}

// Only the last frame is valid, but a frame before it holds data of the previous read.
TEST_F(RpmbTest, ReadRejectsStaleFrameBeforeLastFrame) {
  fake_.reliable_write_sector_count = 4;
  ASSERT_OK(RunCommand(
      {"ufsutil", kRpmbPath, "rpmb", "read", "-n", "4", "-f", OutPath("rpmb-read.bin").c_str()}));
  fake_.unwritten_frame = 1;
  ASSERT_TRUE(files::WriteFile(OutPath("rpmb-untouched.bin").c_str(), "old", 3));
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-s", "8", "-n", "3", "-f",
                            OutPath("rpmb-untouched.bin").c_str()}),
                ZX_ERR_IO_DATA_INTEGRITY);
  EXPECT_TRUE(ErrorContains("nonce"));
  EXPECT_EQ("old", FileContents(OutPath("rpmb-untouched.bin").c_str()));
}

TEST_F(RpmbTest, ReadKeyNotProgrammed) {
  fake_.key_programmed = false;
  ASSERT_TRUE(files::WriteFile(OutPath("rpmb-untouched.bin").c_str(), "old", 3));
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-n", "2", "-f",
                            OutPath("rpmb-untouched.bin").c_str()}),
                ZX_ERR_IO);
  EXPECT_TRUE(ErrorContains("authentication key not yet programmed"));
  EXPECT_EQ("old", FileContents(OutPath("rpmb-untouched.bin").c_str()));
}

TEST_F(RpmbTest, ReadFailureInSecondRequestLeavesFileUntouched) {
  fake_.reliable_write_sector_count = 2;
  ASSERT_TRUE(files::WriteFile(OutPath("rpmb-untouched.bin").c_str(), "old", 3));
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-s", "62", "-n", "4", "-f",
                            OutPath("rpmb-untouched.bin").c_str()}),
                ZX_ERR_IO);
  EXPECT_TRUE(ErrorContains("address failure"));
  EXPECT_EQ(fake_.commands, (std::vector{Out(1), In(2), Out(1), In(2)}));
  EXPECT_EQ("old", FileContents(OutPath("rpmb-untouched.bin").c_str()));
}

TEST_F(RpmbTest, ReadRejectsWrongNonce) {
  fake_.corrupt_nonce = true;
  EXPECT_STATUS(
      RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-f", OutPath("rpmb-read.bin").c_str()}),
      ZX_ERR_IO_DATA_INTEGRITY);
}

TEST_F(RpmbTest, ReadRejectsResponseForOtherBlocks) {
  fake_.corrupt_read_address = true;
  ASSERT_TRUE(files::WriteFile(OutPath("rpmb-untouched.bin").c_str(), "old", 3));
  EXPECT_STATUS(RunCommand({"ufsutil", kRpmbPath, "rpmb", "read", "-s", "5", "-n", "2", "-f",
                            OutPath("rpmb-untouched.bin").c_str()}),
                ZX_ERR_IO_DATA_INTEGRITY);
  EXPECT_TRUE(ErrorContains("address 0x0006"));
  EXPECT_EQ("old", FileContents(OutPath("rpmb-untouched.bin").c_str()));
}

}  // namespace
}  // namespace ufsutil
