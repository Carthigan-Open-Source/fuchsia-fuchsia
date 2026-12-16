// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/bin/dd/dd.h"

#include <fidl/fuchsia.hardware.skipblock/cpp/wire.h>
#include <fidl/fuchsia.hardware.skipblock/cpp/wire_test_base.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <fidl/fuchsia.storage.block/cpp/wire.h>
#include <fidl/fuchsia.storage.block/cpp/wire_test_base.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/fdio/namespace.h>
#include <lib/vfs/cpp/pseudo_dir.h>
#include <lib/vfs/cpp/service.h>
#include <lib/zx/vmo.h>
#include <sys/stat.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/rights.h>

#include <algorithm>
#include <cstdint>
#include <initializer_list>
#include <memory>
#include <mutex>
#include <ranges>
#include <sstream>
#include <string>
#include <string_view>
#include <vector>

#include <gtest/gtest.h>

#include "src/lib/files/file.h"
#include "src/lib/files/scoped_temp_dir.h"
#include "src/storage/lib/block_server/fake_server.h"

namespace dd {
namespace {

struct RunResult {
  zx::result<> status = zx::ok();
  std::string out;
  std::string err;
};

RunResult RunDd(std::initializer_list<std::string_view> extra_args) {
  std::vector<std::string_view> args;
  args.reserve(extra_args.size() + 1);
  args.push_back("dd");
  args.insert(args.end(), extra_args.begin(), extra_args.end());

  std::ostringstream out;
  std::ostringstream err;
  zx::result<> status = Run(args, out, err);
  return RunResult{
      .status = status,
      .out = out.str(),
      .err = err.str(),
  };
}

std::vector<uint8_t> MakePattern(size_t size, uint8_t seed) {
  std::vector<uint8_t> data(size);
  for (size_t i = 0; i < size; ++i) {
    data[i] = static_cast<uint8_t>((i * 31 + seed) & 0xff);
  }
  return data;
}

std::string MakePatternString(size_t size, uint8_t seed) {
  std::vector<uint8_t> bytes = MakePattern(size, seed);
  return std::string(reinterpret_cast<const char*>(bytes.data()), bytes.size());
}

TEST(ParseSizeTest, PlainNumbers) {
  EXPECT_EQ(ParseSize("0"), 0u);
  EXPECT_EQ(ParseSize("1"), 1u);
  EXPECT_EQ(ParseSize("512"), 512u);
  EXPECT_EQ(ParseSize("123456"), 123456u);
}

TEST(ParseSizeTest, Suffixes) {
  EXPECT_EQ(ParseSize("7c"), 7u);
  EXPECT_EQ(ParseSize("5w"), 10u);
  EXPECT_EQ(ParseSize("3b"), 1536u);
  EXPECT_EQ(ParseSize("4kB"), 4000u);
  EXPECT_EQ(ParseSize("4K"), 4096u);
  EXPECT_EQ(ParseSize("2MB"), 2'000'000u);
  EXPECT_EQ(ParseSize("2M"), 2u << 20);
  EXPECT_EQ(ParseSize("2xM"), 2u << 20);
  EXPECT_EQ(ParseSize("1GB"), 1'000'000'000u);
  EXPECT_EQ(ParseSize("1G"), uint64_t{1} << 30);
}

TEST(ParseSizeTest, InvalidStrings) {
  EXPECT_EQ(ParseSize("").status_value(), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(ParseSize("-1").status_value(), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(ParseSize("abc").status_value(), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(ParseSize(" 512").status_value(), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(ParseSize("10X").status_value(), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(ParseSize("10kb").status_value(), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(ParseSize("10MBx").status_value(), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(ParseSize("99999999999999999999999999999").status_value(), ZX_ERR_OUT_OF_RANGE);
  EXPECT_EQ(ParseSize("18446744073709551615G").status_value(), ZX_ERR_OUT_OF_RANGE);
}

TEST(ParseArgsTest, DefaultsAndAllOptions) {
  std::ostringstream out;
  std::ostringstream err;
  constexpr std::string_view kArgs[] = {
      "dd", "bs=4K", "count=3", "skip=2", "seek=5", "if=/tmp/src", "of=/tmp/dst",
  };
  zx::result parsed = ParseArgs(kArgs, out, err);
  ASSERT_EQ(parsed.status_value(), ZX_OK);
  ASSERT_TRUE(parsed.value().has_value());
  const DdOptions& options = parsed.value().value();
  EXPECT_TRUE(options.use_count);
  EXPECT_EQ(options.count, 3u);
  EXPECT_EQ(options.input_bs, 4096u);
  EXPECT_EQ(options.output_bs, 4096u);
  EXPECT_EQ(options.input_skip, 2u);
  EXPECT_EQ(options.output_seek, 5u);
  EXPECT_EQ(options.input, "/tmp/src");
  EXPECT_EQ(options.output, "/tmp/dst");
  EXPECT_TRUE(out.str().empty());
  EXPECT_TRUE(err.str().empty());
}

TEST(ParseArgsTest, SeparateInputAndOutputBlockSizes) {
  std::ostringstream out;
  std::ostringstream err;
  constexpr std::string_view kArgs[] = {"dd", "ibs=512", "obs=2K"};
  zx::result parsed = ParseArgs(kArgs, out, err);
  ASSERT_EQ(parsed.status_value(), ZX_OK);
  ASSERT_TRUE(parsed.value().has_value());
  const DdOptions& options = parsed.value().value();
  EXPECT_EQ(options.input_bs, 512u);
  EXPECT_EQ(options.output_bs, 2048u);
  EXPECT_FALSE(options.use_count);
}

TEST(ParseArgsTest, HelpPrintsUsageToOut) {
  RunResult res = RunDd({"--help"});
  EXPECT_EQ(res.status.status_value(), ZX_OK);
  EXPECT_NE(res.out.find("Usage: dd [OPTIONS]"), std::string::npos);
  EXPECT_TRUE(res.err.empty());
}

TEST(ParseArgsTest, InvalidArgsReturnExpectedErrors) {
  {
    std::ostringstream out;
    std::ostringstream err;
    constexpr std::string_view kArgs[] = {"dd", "conv=sync"};
    EXPECT_EQ(ParseArgs(kArgs, out, err).status_value(), ZX_ERR_NOT_SUPPORTED);
    EXPECT_NE(err.str().find("conv=sync"), std::string::npos);
  }
  {
    std::ostringstream out;
    std::ostringstream err;
    constexpr std::string_view kArgs[] = {"dd", "foo=bar"};
    EXPECT_EQ(ParseArgs(kArgs, out, err).status_value(), ZX_ERR_INVALID_ARGS);
    EXPECT_NE(err.str().find("Usage: dd [OPTIONS]"), std::string::npos);
  }
  {
    std::ostringstream out;
    std::ostringstream err;
    constexpr std::string_view kArgs[] = {"dd", "bs=nope"};
    EXPECT_EQ(ParseArgs(kArgs, out, err).status_value(), ZX_ERR_INVALID_ARGS);
    EXPECT_NE(err.str().find("Couldn't parse size string"), std::string::npos);
  }
  {
    std::ostringstream out;
    std::ostringstream err;
    constexpr std::string_view kArgs[] = {"dd", "count=-5"};
    EXPECT_EQ(ParseArgs(kArgs, out, err).status_value(), ZX_ERR_INVALID_ARGS);
  }
  {
    std::ostringstream out;
    std::ostringstream err;
    constexpr std::string_view kArgs[] = {"dd", "bs=18446744073709551615G"};
    EXPECT_EQ(ParseArgs(kArgs, out, err).status_value(), ZX_ERR_OUT_OF_RANGE);
  }
}

TEST(PathClassificationTest, IsBlockPath) {
  EXPECT_TRUE(IsBlockPath("/dev/sys/platform/00:2d/ramctl/ramdisk-0/block"));
  EXPECT_TRUE(IsBlockPath("/block/000/fuchsia.storage.block.Block"));
  EXPECT_TRUE(IsBlockPath("/debug_block/000/fuchsia.storage.block.Block"));

  EXPECT_FALSE(IsBlockPath("/tmp/block"));
  EXPECT_FALSE(IsBlockPath("/block/000/other"));
  EXPECT_FALSE(IsBlockPath("/dev/class/skip-block/000"));
  EXPECT_FALSE(IsBlockPath("/dev/sys/platform/raw_nand/nand/zircon-a/skip-block"));
}

TEST(PathClassificationTest, IsSkipBlockPath) {
  EXPECT_TRUE(IsSkipBlockPath("/dev/class/skip-block/000"));
  EXPECT_TRUE(IsSkipBlockPath("/dev/sys/platform/raw_nand/aml-raw_nand/nand/zircon-a/skip-block"));

  EXPECT_FALSE(IsSkipBlockPath("/tmp/skip-block"));
  EXPECT_FALSE(IsSkipBlockPath("/block/000/fuchsia.storage.block.Block"));
  EXPECT_FALSE(IsSkipBlockPath("/dev/sys/platform/00:2d/ramctl/ramdisk-0/block"));
}

TEST(DdFileTest, CopyFullFileWithoutCountSucceedsOnEof) {
  files::ScopedTempDir temp_dir;
  std::string in_path = temp_dir.path() + "/in.bin";
  std::string out_path = temp_dir.path() + "/out.bin";

  std::string expected = MakePatternString(2048, 0x11);
  ASSERT_TRUE(files::WriteFile(in_path, expected));

  std::string if_arg = "if=" + in_path;
  std::string of_arg = "of=" + out_path;
  RunResult res = RunDd({if_arg, of_arg, "bs=512"});
  EXPECT_EQ(res.status.status_value(), ZX_OK);
  EXPECT_NE(res.out.find("4+0 records in\n"), std::string::npos);
  EXPECT_NE(res.out.find("4+0 records out\n"), std::string::npos);
  EXPECT_NE(res.out.find("2048 bytes copied"), std::string::npos);
  EXPECT_TRUE(res.err.empty());

  std::string actual;
  ASSERT_TRUE(files::ReadFileToString(out_path, &actual));
  EXPECT_EQ(actual, expected);

  struct stat st = {};
  ASSERT_EQ(stat(out_path.c_str(), &st), 0);
  EXPECT_EQ(st.st_size, static_cast<off_t>(expected.size()));
}

TEST(DdFileTest, CopyEmptyFileSucceeds) {
  files::ScopedTempDir temp_dir;
  std::string in_path = temp_dir.path() + "/empty.bin";
  std::string out_path = temp_dir.path() + "/out.bin";

  ASSERT_TRUE(files::WriteFile(in_path, ""));

  std::string if_arg = "if=" + in_path;
  std::string of_arg = "of=" + out_path;
  RunResult res = RunDd({if_arg, of_arg});
  EXPECT_EQ(res.status.status_value(), ZX_OK);
  EXPECT_NE(res.out.find("0+0 records in\n"), std::string::npos);
  EXPECT_NE(res.out.find("0+0 records out\n"), std::string::npos);
  EXPECT_TRUE(res.err.empty());

  std::string actual;
  ASSERT_TRUE(files::ReadFileToString(out_path, &actual));
  EXPECT_TRUE(actual.empty());
}

TEST(DdFileTest, CopyWithCountZeroCreatesEmptyOutput) {
  files::ScopedTempDir temp_dir;
  std::string in_path = temp_dir.path() + "/in.bin";
  std::string out_path = temp_dir.path() + "/out.bin";

  ASSERT_TRUE(files::WriteFile(in_path, MakePatternString(1024, 0x22)));

  std::string if_arg = "if=" + in_path;
  std::string of_arg = "of=" + out_path;
  RunResult res = RunDd({if_arg, of_arg, "bs=512", "count=0"});
  EXPECT_EQ(res.status.status_value(), ZX_OK);
  EXPECT_NE(res.out.find("0+0 records in\n"), std::string::npos);
  EXPECT_NE(res.out.find("0+0 records out\n"), std::string::npos);
  EXPECT_TRUE(res.err.empty());

  std::string actual;
  ASSERT_TRUE(files::ReadFileToString(out_path, &actual));
  EXPECT_TRUE(actual.empty());
}

TEST(DdFileTest, CopyWithCountSkipAndSeek) {
  files::ScopedTempDir temp_dir;
  std::string in_path = temp_dir.path() + "/in.bin";
  std::string out_path = temp_dir.path() + "/out.bin";

  std::string input = MakePatternString(4096, 0x33);
  std::string existing_output(4096, '\xAA');
  ASSERT_TRUE(files::WriteFile(in_path, input));
  ASSERT_TRUE(files::WriteFile(out_path, existing_output));

  std::string if_arg = "if=" + in_path;
  std::string of_arg = "of=" + out_path;
  RunResult res = RunDd({if_arg, of_arg, "bs=512", "skip=2", "seek=3", "count=2"});
  EXPECT_EQ(res.status.status_value(), ZX_OK);
  EXPECT_NE(res.out.find("2+0 records in\n"), std::string::npos);
  EXPECT_NE(res.out.find("2+0 records out\n"), std::string::npos);
  EXPECT_NE(res.out.find("1024 bytes copied"), std::string::npos);

  std::string actual;
  ASSERT_TRUE(files::ReadFileToString(out_path, &actual));
  std::string expected = existing_output;
  expected.replace(3 * 512, 2 * 512, input.substr(2 * 512, 2 * 512));
  EXPECT_EQ(actual, expected);
}

TEST(DdFileTest, CopyWithCountExceedingInputSucceedsOnEof) {
  files::ScopedTempDir temp_dir;
  std::string in_path = temp_dir.path() + "/in.bin";
  std::string out_path = temp_dir.path() + "/out.bin";

  std::string expected = MakePatternString(1024, 0x44);
  ASSERT_TRUE(files::WriteFile(in_path, expected));

  std::string if_arg = "if=" + in_path;
  std::string of_arg = "of=" + out_path;
  RunResult res = RunDd({if_arg, of_arg, "bs=512", "count=10"});
  EXPECT_EQ(res.status.status_value(), ZX_OK);
  EXPECT_NE(res.out.find("2+0 records in\n"), std::string::npos);
  EXPECT_NE(res.out.find("2+0 records out\n"), std::string::npos);

  std::string actual;
  ASSERT_TRUE(files::ReadFileToString(out_path, &actual));
  EXPECT_EQ(actual, expected);
}

TEST(DdFileTest, CopyWithDifferentInputAndOutputBlockSizes) {
  files::ScopedTempDir temp_dir;
  std::string in_path = temp_dir.path() + "/in.bin";
  std::string out1_path = temp_dir.path() + "/out1.bin";
  std::string out2_path = temp_dir.path() + "/out2.bin";

  std::string expected = MakePatternString(4096, 0x55);
  ASSERT_TRUE(files::WriteFile(in_path, expected));

  std::string if_arg = "if=" + in_path;
  std::string of1_arg = "of=" + out1_path;
  RunResult res1 = RunDd({if_arg, of1_arg, "ibs=512", "obs=1024"});
  EXPECT_EQ(res1.status.status_value(), ZX_OK);
  EXPECT_NE(res1.out.find("4096 bytes copied"), std::string::npos);
  std::string actual1;
  ASSERT_TRUE(files::ReadFileToString(out1_path, &actual1));
  EXPECT_EQ(actual1, expected);

  std::string of2_arg = "of=" + out2_path;
  RunResult res2 = RunDd({if_arg, of2_arg, "ibs=1024", "obs=512"});
  EXPECT_EQ(res2.status.status_value(), ZX_OK);
  EXPECT_NE(res2.out.find("4096 bytes copied"), std::string::npos);
  std::string actual2;
  ASSERT_TRUE(files::ReadFileToString(out2_path, &actual2));
  EXPECT_EQ(actual2, expected);
}

TEST(DdFileTest, MissingInputFileFailsWithoutCreatingIt) {
  files::ScopedTempDir temp_dir;
  std::string missing_path = temp_dir.path() + "/does_not_exist.bin";
  std::string out_path = temp_dir.path() + "/out.bin";

  std::string if_arg = "if=" + missing_path;
  std::string of_arg = "of=" + out_path;
  RunResult res = RunDd({if_arg, of_arg});
  EXPECT_EQ(res.status.status_value(), ZX_ERR_NOT_FOUND);
  EXPECT_NE(res.err.find("Failed to open"), std::string::npos);
  EXPECT_FALSE(files::IsFile(missing_path));
}

TEST(DdFileTest, ValidationErrors) {
  files::ScopedTempDir temp_dir;
  std::string in_path = temp_dir.path() + "/in.bin";
  std::string out_path = temp_dir.path() + "/out.bin";
  ASSERT_TRUE(files::WriteFile(in_path, MakePatternString(512, 0x66)));

  std::string if_arg = "if=" + in_path;
  std::string of_arg = "of=" + out_path;

  // Missing if= or of= (stdin/stdout unsupported).
  {
    RunResult res = RunDd({of_arg});
    EXPECT_EQ(res.status.status_value(), ZX_ERR_INVALID_ARGS);
    EXPECT_NE(res.err.find("stdin"), std::string::npos);
  }
  {
    RunResult res = RunDd({if_arg});
    EXPECT_EQ(res.status.status_value(), ZX_ERR_INVALID_ARGS);
    EXPECT_NE(res.err.find("stdout"), std::string::npos);
  }

  // Zero block sizes.
  EXPECT_EQ(RunDd({if_arg, of_arg, "bs=0"}).status.status_value(), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(RunDd({if_arg, of_arg, "ibs=0"}).status.status_value(), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(RunDd({if_arg, of_arg, "obs=0"}).status.status_value(), ZX_ERR_INVALID_ARGS);

  // Non-multiple ibs/obs.
  EXPECT_EQ(RunDd({if_arg, of_arg, "ibs=300", "obs=512"}).status.status_value(),
            ZX_ERR_INVALID_ARGS);

  // Partial (unaligned) input file fails because partial reads are unsupported.
  std::string partial_in = temp_dir.path() + "/partial.bin";
  ASSERT_TRUE(files::WriteFile(partial_in, MakePatternString(300, 0x77)));
  std::string partial_if_arg = "if=" + partial_in;
  RunResult partial_res = RunDd({partial_if_arg, of_arg, "bs=512"});
  EXPECT_EQ(partial_res.status.status_value(), ZX_ERR_IO);
  EXPECT_NE(partial_res.err.find("Failed to read"), std::string::npos);
}

class StubBlockServer final : public fidl::testing::WireTestBase<fuchsia_storage_block::Block> {
 public:
  explicit StubBlockServer(zx::result<fuchsia_storage_block::wire::BlockInfo> info_result)
      : info_result_(info_result) {}

  void Bind(async_dispatcher_t* dispatcher,
            fidl::ServerEnd<fuchsia_storage_block::Block> server_end) {
    bindings_.AddBinding(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  void GetInfo(GetInfoCompleter::Sync& completer) override {
    if (info_result_.is_error()) {
      completer.ReplyError(info_result_.error_value());
    } else {
      completer.ReplySuccess(*info_result_);
    }
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

 private:
  zx::result<fuchsia_storage_block::wire::BlockInfo> info_result_;
  fidl::ServerBindingGroup<fuchsia_storage_block::Block> bindings_;
};

class FakeSkipBlockServer final
    : public fidl::testing::WireTestBase<fuchsia_hardware_skipblock::SkipBlock> {
 public:
  FakeSkipBlockServer(uint64_t block_size, uint32_t block_count)
      : block_size_(block_size), block_count_(block_count), data_(block_size * block_count, 0) {}

  void Bind(async_dispatcher_t* dispatcher,
            fidl::ServerEnd<fuchsia_hardware_skipblock::SkipBlock> server_end) {
    bindings_.AddBinding(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  void set_get_info_status(zx_status_t status) {
    std::lock_guard lock(mutex_);
    get_info_status_ = status;
  }

  void set_read_status(zx_status_t status) {
    std::lock_guard lock(mutex_);
    read_status_ = status;
  }

  void set_write_status(zx_status_t status) {
    std::lock_guard lock(mutex_);
    write_status_ = status;
  }

  void SetData(const std::vector<uint8_t>& data) {
    std::lock_guard lock(mutex_);
    ZX_ASSERT(data.size() == data_.size());
    data_ = data;
  }

  std::vector<uint8_t> GetData() {
    std::lock_guard lock(mutex_);
    return data_;
  }

  void GetPartitionInfo(GetPartitionInfoCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    fuchsia_hardware_skipblock::wire::PartitionInfo info = {};
    info.block_size_bytes = block_size_;
    info.partition_block_count = block_count_;
    completer.Reply(get_info_status_, info);
  }

  void Read(ReadRequestView request, ReadCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    if (read_status_ != ZX_OK) {
      completer.Reply(read_status_);
      return;
    }
    const auto& op = request->op;
    if (static_cast<uint64_t>(op.block) + op.block_count > block_count_) {
      completer.Reply(ZX_ERR_OUT_OF_RANGE);
      return;
    }
    size_t offset = static_cast<size_t>(op.block) * block_size_;
    size_t length = static_cast<size_t>(op.block_count) * block_size_;
    zx_status_t status = op.vmo.write(data_.data() + offset, op.vmo_offset, length);
    completer.Reply(status);
  }

  void Write(WriteRequestView request, WriteCompleter::Sync& completer) override {
    std::lock_guard lock(mutex_);
    if (write_status_ != ZX_OK) {
      completer.Reply(write_status_, false);
      return;
    }
    const auto& op = request->op;
    if (static_cast<uint64_t>(op.block) + op.block_count > block_count_) {
      completer.Reply(ZX_ERR_OUT_OF_RANGE, false);
      return;
    }
    size_t offset = static_cast<size_t>(op.block) * block_size_;
    size_t length = static_cast<size_t>(op.block_count) * block_size_;
    zx_status_t status = op.vmo.read(data_.data() + offset, op.vmo_offset, length);
    completer.Reply(status, false);
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "unexpected call to " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

 private:
  std::mutex mutex_;
  uint64_t block_size_;
  uint32_t block_count_;
  zx_status_t get_info_status_ = ZX_OK;
  zx_status_t read_status_ = ZX_OK;
  zx_status_t write_status_ = ZX_OK;
  std::vector<uint8_t> data_;
  fidl::ServerBindingGroup<fuchsia_hardware_skipblock::SkipBlock> bindings_;
};

class DdDeviceTest : public ::testing::Test {
 protected:
  static constexpr uint32_t kBlockSize = 512;
  static constexpr uint64_t kBlockDeviceBytes = 16384;  // 4 pages, 32 x 512B blocks.
  static constexpr uint64_t kBlockCount = kBlockDeviceBytes / kBlockSize;

  static constexpr uint64_t kSkipBlockSize = 4096;
  static constexpr uint32_t kSkipBlockCount = 4;
  static constexpr uint64_t kSkipBlockDeviceBytes = kSkipBlockSize * kSkipBlockCount;

  static constexpr std::string_view kBlock0If = "if=/block/000/fuchsia.storage.block.Block";
  static constexpr std::string_view kBlock0Of = "of=/block/000/fuchsia.storage.block.Block";
  static constexpr std::string_view kBlock1Of = "of=/block/001/fuchsia.storage.block.Block";
  static constexpr std::string_view kErrorBlockIf = "if=/block/err/fuchsia.storage.block.Block";
  static constexpr std::string_view kZeroBlockIf = "if=/block/zero/fuchsia.storage.block.Block";
  static constexpr std::string_view kSkipBlock0If = "if=/dev/class/skip-block/000";
  static constexpr std::string_view kSkipBlock0Of = "of=/dev/class/skip-block/000";
  static constexpr std::string_view kSkipBlock1Of = "of=/dev/class/skip-block/001";
  static constexpr std::string_view kSkipBlockZeroIf = "if=/dev/class/skip-block/zero";

  void SetUp() override {
    block_0_ = CreateFakeBlockServer(kBlockSize, kBlockCount, &block_0_vmo_);
    block_1_ = CreateFakeBlockServer(kBlockSize, kBlockCount, &block_1_vmo_);
    error_block_ = std::make_unique<StubBlockServer>(zx::error(ZX_ERR_IO));
    zero_block_ = std::make_unique<StubBlockServer>(
        zx::ok(fuchsia_storage_block::wire::BlockInfo{.block_count = 1, .block_size = 0}));
    skip_block_0_ = std::make_unique<FakeSkipBlockServer>(kSkipBlockSize, kSkipBlockCount);
    skip_block_1_ = std::make_unique<FakeSkipBlockServer>(kSkipBlockSize, kSkipBlockCount);
    skip_block_zero_ = std::make_unique<FakeSkipBlockServer>(0, 1);

    block_root_ = std::make_unique<vfs::PseudoDir>();
    AddBlockEntry(block_root_.get(), "000", block_0_.get());
    AddBlockEntry(block_root_.get(), "001", block_1_.get());
    AddStubBlockEntry(block_root_.get(), "err", error_block_.get(), loop_.dispatcher());
    AddStubBlockEntry(block_root_.get(), "zero", zero_block_.get(), loop_.dispatcher());

    dev_root_ = std::make_unique<vfs::PseudoDir>();
    auto class_dir = std::make_unique<vfs::PseudoDir>();
    auto skip_dir = std::make_unique<vfs::PseudoDir>();
    ASSERT_EQ(skip_dir->AddEntry(
                  "000", std::make_unique<vfs::Service>(
                             [this](fidl::ServerEnd<fuchsia_hardware_skipblock::SkipBlock> server) {
                               skip_block_0_->Bind(loop_.dispatcher(), std::move(server));
                             })),
              ZX_OK);
    ASSERT_EQ(skip_dir->AddEntry(
                  "001", std::make_unique<vfs::Service>(
                             [this](fidl::ServerEnd<fuchsia_hardware_skipblock::SkipBlock> server) {
                               skip_block_1_->Bind(loop_.dispatcher(), std::move(server));
                             })),
              ZX_OK);
    ASSERT_EQ(skip_dir->AddEntry(
                  "zero", std::make_unique<vfs::Service>(
                              [this](fidl::ServerEnd<fuchsia_hardware_skipblock::SkipBlock> s) {
                                skip_block_zero_->Bind(loop_.dispatcher(), std::move(s));
                              })),
              ZX_OK);
    ASSERT_EQ(class_dir->AddEntry("skip-block", std::move(skip_dir)), ZX_OK);
    ASSERT_EQ(dev_root_->AddEntry("class", std::move(class_dir)), ZX_OK);

    ASSERT_EQ(loop_.StartThread("dd-test-vfs"), ZX_OK);

    fdio_ns_t* ns = nullptr;
    ASSERT_EQ(fdio_ns_get_installed(&ns), ZX_OK);

    auto [block_client, block_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    ASSERT_EQ(block_root_->Serve(fuchsia_io::kPermReadable | fuchsia_io::kPermWritable,
                                 std::move(block_server), loop_.dispatcher()),
              ZX_OK);
    ASSERT_EQ(fdio_ns_bind(ns, "/block", block_client.TakeChannel().release()), ZX_OK);
    block_bound_ = true;

    auto [dev_client, dev_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    ASSERT_EQ(dev_root_->Serve(fuchsia_io::kPermReadable | fuchsia_io::kPermWritable,
                               std::move(dev_server), loop_.dispatcher()),
              ZX_OK);
    ASSERT_EQ(fdio_ns_bind(ns, "/dev", dev_client.TakeChannel().release()), ZX_OK);
    dev_bound_ = true;
  }

  void TearDown() override {
    fdio_ns_t* ns = nullptr;
    if (fdio_ns_get_installed(&ns) == ZX_OK) {
      if (block_bound_) {
        fdio_ns_unbind(ns, "/block");
      }
      if (dev_bound_) {
        fdio_ns_unbind(ns, "/dev");
      }
    }
    loop_.Shutdown();
  }

  static std::vector<uint8_t> ReadVmo(const zx::vmo& vmo, size_t size) {
    std::vector<uint8_t> buf(size);
    ZX_ASSERT(vmo.read(buf.data(), 0, size) == ZX_OK);
    return buf;
  }

  static void WriteVmo(const zx::vmo& vmo, const std::vector<uint8_t>& data) {
    ZX_ASSERT(vmo.write(data.data(), 0, data.size()) == ZX_OK);
  }

  async::Loop loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  std::unique_ptr<block_server::FakeServer> block_0_;
  std::unique_ptr<block_server::FakeServer> block_1_;
  std::unique_ptr<StubBlockServer> error_block_;
  std::unique_ptr<StubBlockServer> zero_block_;
  std::unique_ptr<FakeSkipBlockServer> skip_block_0_;
  std::unique_ptr<FakeSkipBlockServer> skip_block_1_;
  std::unique_ptr<FakeSkipBlockServer> skip_block_zero_;
  std::unique_ptr<vfs::PseudoDir> block_root_;
  std::unique_ptr<vfs::PseudoDir> dev_root_;
  zx::vmo block_0_vmo_;
  zx::vmo block_1_vmo_;
  files::ScopedTempDir temp_dir_;
  bool block_bound_ = false;
  bool dev_bound_ = false;

 private:
  static std::unique_ptr<block_server::FakeServer> CreateFakeBlockServer(uint32_t block_size,
                                                                         uint64_t block_count,
                                                                         zx::vmo* vmo_out) {
    zx::vmo vmo;
    ZX_ASSERT(zx::vmo::create(block_size * block_count, 0, &vmo) == ZX_OK);
    ZX_ASSERT(vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, vmo_out) == ZX_OK);
    block_server::PartitionInfo info = {};
    info.block_count = block_count;
    info.block_size = block_size;
    info.type_guid[0] = 1;
    info.instance_guid[0] = 2;
    info.name = "dd-test";
    return std::make_unique<block_server::FakeServer>(info, std::move(vmo));
  }

  static void AddBlockEntry(vfs::PseudoDir* root, const char* name,
                            block_server::FakeServer* server) {
    auto dir = std::make_unique<vfs::PseudoDir>();
    ASSERT_EQ(dir->AddEntry("fuchsia.storage.block.Block",
                            std::make_unique<vfs::Service>(
                                [server](fidl::ServerEnd<fuchsia_storage_block::Block> request) {
                                  server->Serve(std::move(request));
                                })),
              ZX_OK);
    ASSERT_EQ(root->AddEntry(name, std::move(dir)), ZX_OK);
  }

  static void AddStubBlockEntry(vfs::PseudoDir* root, const char* name, StubBlockServer* server,
                                async_dispatcher_t* dispatcher) {
    auto dir = std::make_unique<vfs::PseudoDir>();
    ASSERT_EQ(
        dir->AddEntry("fuchsia.storage.block.Block",
                      std::make_unique<vfs::Service>(
                          [server, dispatcher](fidl::ServerEnd<fuchsia_storage_block::Block> req) {
                            server->Bind(dispatcher, std::move(req));
                          })),
        ZX_OK);
    ASSERT_EQ(root->AddEntry(name, std::move(dir)), ZX_OK);
  }
};

TEST_F(DdDeviceTest, FileToBlockAndBlockToFile) {
  std::string in_path = temp_dir_.path() + "/in.bin";
  std::string out_path = temp_dir_.path() + "/out.bin";

  std::vector<uint8_t> payload = MakePattern(4096, 0x10);
  ASSERT_TRUE(files::WriteFile(in_path, reinterpret_cast<const char*>(payload.data()),
                               static_cast<ssize_t>(payload.size())));

  // Write 4096 bytes into block_0 starting at seek=2 (2 * 1024 = 2048 bytes = 4 device blocks).
  std::string if_arg = "if=" + in_path;
  RunResult write_res = RunDd({if_arg, kBlock0Of, "bs=1024", "seek=2"});
  EXPECT_EQ(write_res.status.status_value(), ZX_OK);
  EXPECT_NE(write_res.out.find("4+0 records out\n"), std::string::npos);
  EXPECT_TRUE(write_res.err.empty());

  std::vector<uint8_t> block_contents = ReadVmo(block_0_vmo_, kBlockDeviceBytes);
  std::vector<uint8_t> expected_block(kBlockDeviceBytes, 0);
  std::ranges::copy(payload, expected_block.begin() + 2048);
  EXPECT_EQ(block_contents, expected_block);

  // Read the entire block device back to a regular file without count= (verifies clean EOF).
  std::string of_arg = "of=" + out_path;
  RunResult read_res = RunDd({kBlock0If, of_arg, "bs=1024"});
  EXPECT_EQ(read_res.status.status_value(), ZX_OK);
  EXPECT_NE(read_res.out.find("16+0 records in\n"), std::string::npos);
  EXPECT_TRUE(read_res.err.empty());

  std::vector<uint8_t> read_back;
  ASSERT_TRUE(files::ReadFileToVector(out_path, &read_back));
  EXPECT_EQ(read_back, expected_block);
}

TEST_F(DdDeviceTest, BlockToBlockWithScaledSkipAndSeek) {
  std::vector<uint8_t> src_data = MakePattern(kBlockDeviceBytes, 0x25);
  WriteVmo(block_0_vmo_, src_data);

  // bs=1024 is 2x the 512B device block size; skip=3 skips 3072 bytes, seek=4 seeks 4096 bytes.
  RunResult res = RunDd({kBlock0If, kBlock1Of, "bs=1024", "skip=3", "seek=4", "count=2"});
  EXPECT_EQ(res.status.status_value(), ZX_OK);
  EXPECT_NE(res.out.find("2+0 records out\n"), std::string::npos);
  EXPECT_TRUE(res.err.empty());

  std::vector<uint8_t> actual = ReadVmo(block_1_vmo_, kBlockDeviceBytes);
  std::vector<uint8_t> expected(kBlockDeviceBytes, 0);
  std::copy(src_data.begin() + 3072, src_data.begin() + 3072 + 2048, expected.begin() + 4096);
  EXPECT_EQ(actual, expected);
}

TEST_F(DdDeviceTest, BlockErrors) {
  std::string out_path = temp_dir_.path() + "/out.bin";
  std::string in_path = temp_dir_.path() + "/in.bin";
  ASSERT_TRUE(files::WriteFile(in_path, MakePatternString(4096, 0x30)));

  std::string if_arg = "if=" + in_path;
  std::string of_arg = "of=" + out_path;

  // Unaligned block size (not a multiple of 512).
  {
    RunResult res = RunDd({kBlock0If, of_arg, "bs=300", "count=1"});
    EXPECT_EQ(res.status.status_value(), ZX_ERR_INVALID_ARGS);
    EXPECT_NE(res.err.find("must be a multiple"), std::string::npos);
  }

  // Write past end of block device.
  {
    RunResult res = RunDd({if_arg, kBlock0Of, "bs=4096", "seek=4"});
    EXPECT_EQ(res.status.status_value(), ZX_ERR_OUT_OF_RANGE);
    EXPECT_NE(res.err.find("Failed to write"), std::string::npos);
  }

  // Server returning an application error from GetInfo().
  {
    RunResult res = RunDd({kErrorBlockIf, of_arg, "bs=512", "count=1"});
    EXPECT_EQ(res.status.status_value(), ZX_ERR_IO);
    EXPECT_NE(res.err.find("Failed to open"), std::string::npos);
  }

  // Server reporting a zero block size.
  {
    RunResult res = RunDd({kZeroBlockIf, of_arg, "bs=512", "count=1"});
    EXPECT_EQ(res.status.status_value(), ZX_ERR_INVALID_ARGS);
    EXPECT_NE(res.err.find("Failed to open"), std::string::npos);
  }

  // Partial trailing read that straddles EOF fails with ZX_ERR_OUT_OF_RANGE instead of clean EOF.
  // 16384 bytes with bs=6144 copies 2 full records (12288 bytes) and leaves 4096 trailing bytes.
  {
    RunResult res = RunDd({kBlock0If, of_arg, "bs=6144"});
    EXPECT_EQ(res.status.status_value(), ZX_ERR_OUT_OF_RANGE);
    EXPECT_NE(res.out.find("2+0 records in\n"), std::string::npos);
    EXPECT_NE(res.err.find("Failed to read"), std::string::npos);
  }
}

TEST_F(DdDeviceTest, FileToSkipBlockAndSkipBlockToFile) {
  std::string in_path = temp_dir_.path() + "/in.bin";
  std::string out_path = temp_dir_.path() + "/out.bin";

  std::vector<uint8_t> payload = MakePattern(kSkipBlockSize * 2, 0x41);
  ASSERT_TRUE(files::WriteFile(in_path, reinterpret_cast<const char*>(payload.data()),
                               static_cast<ssize_t>(payload.size())));

  std::string if_arg = "if=" + in_path;
  RunResult write_res = RunDd({if_arg, kSkipBlock0Of, "bs=4096", "seek=1"});
  EXPECT_EQ(write_res.status.status_value(), ZX_OK);
  EXPECT_NE(write_res.out.find("2+0 records out\n"), std::string::npos);
  EXPECT_TRUE(write_res.err.empty());

  std::vector<uint8_t> expected(kSkipBlockDeviceBytes, 0);
  std::ranges::copy(payload, expected.begin() + kSkipBlockSize);
  EXPECT_EQ(skip_block_0_->GetData(), expected);

  // Read entire skip-block partition without count= (verifies clean EOF).
  std::string of_arg = "of=" + out_path;
  RunResult read_res = RunDd({kSkipBlock0If, of_arg, "bs=4096"});
  EXPECT_EQ(read_res.status.status_value(), ZX_OK);
  EXPECT_NE(read_res.out.find("4+0 records in\n"), std::string::npos);
  EXPECT_TRUE(read_res.err.empty());

  std::vector<uint8_t> read_back;
  ASSERT_TRUE(files::ReadFileToVector(out_path, &read_back));
  EXPECT_EQ(read_back, expected);
}

TEST_F(DdDeviceTest, SkipBlockToSkipBlockWithScaledSkipAndSeek) {
  std::vector<uint8_t> src_data = MakePattern(kSkipBlockDeviceBytes, 0x52);
  skip_block_0_->SetData(src_data);

  // bs=8192 is 2x the 4096B skip-block size; skip=1 copies blocks [2, 3] into dst blocks [2, 3].
  RunResult res = RunDd({kSkipBlock0If, kSkipBlock1Of, "bs=8192", "skip=1", "seek=1", "count=1"});
  EXPECT_EQ(res.status.status_value(), ZX_OK);
  EXPECT_NE(res.out.find("1+0 records out\n"), std::string::npos);
  EXPECT_TRUE(res.err.empty());

  std::vector<uint8_t> expected(kSkipBlockDeviceBytes, 0);
  std::copy(src_data.begin() + 8192, src_data.begin() + 16384, expected.begin() + 8192);
  EXPECT_EQ(skip_block_1_->GetData(), expected);
}

TEST_F(DdDeviceTest, SkipBlockErrors) {
  std::string in_path = temp_dir_.path() + "/in.bin";
  std::string out_path = temp_dir_.path() + "/out.bin";
  ASSERT_TRUE(files::WriteFile(in_path, MakePatternString(kSkipBlockSize, 0x63)));

  std::string if_arg = "if=" + in_path;
  std::string of_arg = "of=" + out_path;

  // Unaligned block size (not a multiple of 4096).
  EXPECT_EQ(RunDd({kSkipBlock0If, of_arg, "bs=512", "count=1"}).status.status_value(),
            ZX_ERR_INVALID_ARGS);

  // Write past end of skip-block partition.
  EXPECT_EQ(RunDd({if_arg, kSkipBlock0Of, "bs=4096", "seek=4"}).status.status_value(),
            ZX_ERR_OUT_OF_RANGE);

  // GetPartitionInfo error.
  skip_block_0_->set_get_info_status(ZX_ERR_IO);
  EXPECT_EQ(RunDd({kSkipBlock0If, of_arg, "bs=4096", "count=1"}).status.status_value(), ZX_ERR_IO);
  skip_block_0_->set_get_info_status(ZX_OK);

  // Read error.
  skip_block_0_->set_read_status(ZX_ERR_IO);
  EXPECT_EQ(RunDd({kSkipBlock0If, of_arg, "bs=4096", "count=1"}).status.status_value(), ZX_ERR_IO);
  skip_block_0_->set_read_status(ZX_OK);

  // Write error.
  skip_block_0_->set_write_status(ZX_ERR_IO);
  EXPECT_EQ(RunDd({if_arg, kSkipBlock0Of, "bs=4096", "count=1"}).status.status_value(), ZX_ERR_IO);
  skip_block_0_->set_write_status(ZX_OK);

  // Server reporting a zero block size.
  {
    RunResult res = RunDd({kSkipBlockZeroIf, of_arg, "bs=4096", "count=1"});
    EXPECT_EQ(res.status.status_value(), ZX_ERR_INVALID_ARGS);
    EXPECT_NE(res.err.find("Failed to open"), std::string::npos);
  }

  // Partial trailing read that straddles EOF fails with ZX_ERR_OUT_OF_RANGE instead of clean EOF.
  // 16384 bytes with bs=12288 copies 1 full record (12288 bytes) and leaves 4096 trailing bytes.
  {
    RunResult res = RunDd({kSkipBlock0If, of_arg, "bs=12288"});
    EXPECT_EQ(res.status.status_value(), ZX_ERR_OUT_OF_RANGE);
    EXPECT_NE(res.out.find("1+0 records in\n"), std::string::npos);
    EXPECT_NE(res.err.find("Failed to read"), std::string::npos);
  }
}

}  // namespace
}  // namespace dd
