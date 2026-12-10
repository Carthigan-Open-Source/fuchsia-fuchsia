// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.io/cpp/wire.h>
#include <fidl/fuchsia.paver/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/fzl/owned-vmo-mapper.h>
#include <zircon/rights.h>

#include <cstdint>
#include <cstring>
#include <vector>

#include <gtest/gtest.h>

#include "src/firmware/lib/fastboot/sparse_format.h"
#include "src/firmware/lib/fastboot/test/fastboot-test.h"
#include "src/storage/testing/fake-paver.h"

namespace fastboot {
namespace {

constexpr size_t kBlockSize = 4096;

fzl::OwnedVmoMapper MakeMappedVmo(const std::vector<uint8_t>& data) {
  fzl::OwnedVmoMapper mapper;
  ZX_ASSERT(mapper.CreateAndMap(data.size(), "sparse-test-src") == ZX_OK);
  if (!data.empty()) {
    std::memcpy(mapper.start(), data.data(), data.size());
  }
  return mapper;
}

fzl::OwnedVmoMapper MakeFillBuffer(size_t size = kBlockSize) {
  fzl::OwnedVmoMapper fill_buffer;
  ZX_ASSERT(fill_buffer.CreateAndMap(size, "sparse-test-fill") == ZX_OK);
  return fill_buffer;
}

std::vector<uint8_t> MakeSingleBlockRawSparse(uint8_t value = 0x21) {
  return SparseImageBuilder(kBlockSize).RawChunk(std::vector<uint8_t>(kBlockSize, value)).Build();
}

class SparseFormatPartitionIoTest : public testing::Test {
 protected:
  void SetUp() override {
    ASSERT_EQ(loop_.StartThread("fake-paver-partition-io-test"), ZX_OK);
    auto [paver_client, paver_server] = fidl::Endpoints<fuchsia_paver::Paver>::Create();
    fake_paver_.Connect(loop_.dispatcher(), std::move(paver_server));
    paver_.Bind(std::move(paver_client));
  }

  void TearDown() override { loop_.Shutdown(); }

  paver_test::FakePaver& fake_paver() { return fake_paver_; }
  fidl::WireSyncClient<fuchsia_paver::Paver>& paver() { return paver_; }

  fidl::WireSyncClient<fuchsia_paver::PartitionIo> OpenPartitionIo() {
    auto [block_dir_client, block_dir_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    auto [pio_client, pio_server] = fidl::Endpoints<fuchsia_paver::PartitionIo>::Create();
    auto resp = paver_->OpenPartitionIo(std::move(block_dir_client), std::move(pio_server));
    EXPECT_TRUE(resp.ok()) << resp.status_string();
    if (resp.ok()) {
      EXPECT_TRUE(resp->is_ok());
    }
    return fidl::WireSyncClient<fuchsia_paver::PartitionIo>(std::move(pio_client));
  }

 private:
  async::Loop loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  paver_test::FakePaver fake_paver_;
  fidl::WireSyncClient<fuchsia_paver::Paver> paver_;
};

TEST_F(SparseFormatPartitionIoTest, WritesRawFillAndPreservesDontCare) {
  fake_paver().set_partition_io_supported(true);
  constexpr uint8_t kSentinel = 0xee;
  fake_paver().SetPartitionData("super", std::vector<uint8_t>(4 * kBlockSize, kSentinel));

  std::vector<uint8_t> raw(kBlockSize);
  for (size_t i = 0; i < raw.size(); ++i) {
    raw[i] = static_cast<uint8_t>(((i * 13) + 0x11) % 251);
  }
  const std::vector<uint8_t> sparse =
      SparseImageBuilder(kBlockSize).RawChunk(raw).SkipChunk(1).FillChunk(2, 0x33).Build();

  fzl::OwnedVmoMapper src = MakeMappedVmo(sparse);
  fzl::OwnedVmoMapper fill_buffer;
  ASSERT_EQ(fill_buffer.CreateAndMap(kBlockSize, "sparse-test-fill"), ZX_OK);
  auto partition_io = OpenPartitionIo();

  zx::result<> res = Unsparse(src, partition_io, "super", fill_buffer, nullptr);
  ASSERT_TRUE(res.is_ok()) << res.status_string();
  EXPECT_EQ(fake_paver().last_partition_io_partition(), "super");
  EXPECT_EQ(fake_paver().last_partition_io_trailing(),
            fuchsia_paver::wire::TrailingBehavior::kRetain);

  std::vector<uint8_t> expected;
  expected.reserve(4 * kBlockSize);
  expected.insert(expected.end(), raw.begin(), raw.end());
  expected.insert(expected.end(), kBlockSize, kSentinel);
  expected.insert(expected.end(), 2 * kBlockSize, 0x33);
  EXPECT_EQ(fake_paver().GetPartitionData("super"), expected);
}

TEST_F(SparseFormatPartitionIoTest, ReturnsOutOfRangeWhenPayloadExceedsPartition) {
  fake_paver().set_partition_io_supported(true);
  fake_paver().SetPartitionData("small", std::vector<uint8_t>(kBlockSize, 0x00));

  const std::vector<uint8_t> raw(2 * kBlockSize, 0x21);
  fzl::OwnedVmoMapper src = MakeMappedVmo(SparseImageBuilder(kBlockSize).RawChunk(raw).Build());
  fzl::OwnedVmoMapper fill_buffer = MakeFillBuffer();
  auto partition_io = OpenPartitionIo();

  EXPECT_EQ(Unsparse(src, partition_io, "small", fill_buffer, nullptr).status_value(),
            ZX_ERR_OUT_OF_RANGE);
}

TEST_F(SparseFormatPartitionIoTest, ReturnsNotFoundForMissingPartition) {
  fake_paver().set_partition_io_supported(true);
  fzl::OwnedVmoMapper src = MakeMappedVmo(MakeSingleBlockRawSparse());
  fzl::OwnedVmoMapper fill_buffer = MakeFillBuffer();
  auto partition_io = OpenPartitionIo();

  EXPECT_EQ(Unsparse(src, partition_io, "missing", fill_buffer, nullptr).status_value(),
            ZX_ERR_NOT_FOUND);
}

TEST_F(SparseFormatPartitionIoTest, ReturnsDataIntegrityForUnmappedSource) {
  fake_paver().set_partition_io_supported(true);
  fake_paver().SetPartitionData("small", std::vector<uint8_t>(kBlockSize, 0x00));
  fzl::OwnedVmoMapper unmapped_src;
  fzl::OwnedVmoMapper fill_buffer = MakeFillBuffer();
  auto partition_io = OpenPartitionIo();

  EXPECT_EQ(Unsparse(unmapped_src, partition_io, "small", fill_buffer, nullptr).status_value(),
            ZX_ERR_IO_DATA_INTEGRITY);
}

TEST_F(SparseFormatPartitionIoTest, RejectsUnboundPartitionIoClient) {
  fzl::OwnedVmoMapper src = MakeMappedVmo(MakeSingleBlockRawSparse());
  fzl::OwnedVmoMapper fill_buffer = MakeFillBuffer();
  fidl::WireSyncClient<fuchsia_paver::PartitionIo> unbound;

  EXPECT_EQ(Unsparse(src, unbound, "super", fill_buffer, nullptr).status_value(),
            ZX_ERR_BAD_HANDLE);
}

TEST_F(SparseFormatPartitionIoTest, PropagatesPeerClosedOnClosedPartitionIoChannel) {
  fzl::OwnedVmoMapper src = MakeMappedVmo(MakeSingleBlockRawSparse());
  fzl::OwnedVmoMapper fill_buffer = MakeFillBuffer();

  // When `PartitionIo` is unsupported, `OpenPartitionIo` fails and closes the child channel.
  auto [block_dir_client, block_dir_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
  auto [closed_client, closed_server] = fidl::Endpoints<fuchsia_paver::PartitionIo>::Create();
  auto open_resp = paver()->OpenPartitionIo(std::move(block_dir_client), std::move(closed_server));
  ASSERT_TRUE(open_resp.ok()) << open_resp.status_string();
  ASSERT_TRUE(open_resp->is_error());
  EXPECT_EQ(open_resp->error_value(), ZX_ERR_NOT_SUPPORTED);

  fidl::WireSyncClient<fuchsia_paver::PartitionIo> closed_pio(std::move(closed_client));
  EXPECT_EQ(Unsparse(src, closed_pio, "super", fill_buffer, nullptr).status_value(),
            ZX_ERR_PEER_CLOSED);
}

TEST_F(SparseFormatPartitionIoTest, RejectsMisalignedFillBuffer) {
  fake_paver().set_partition_io_supported(true);
  fake_paver().SetPartitionData("super", std::vector<uint8_t>(kBlockSize, 0x00));
  fzl::OwnedVmoMapper src = MakeMappedVmo(MakeSingleBlockRawSparse());
  auto partition_io = OpenPartitionIo();

  zx::vmo bad_fill_vmo;
  ASSERT_EQ(zx::vmo::create(kBlockSize, 0, &bad_fill_vmo), ZX_OK);
  fzl::OwnedVmoMapper bad_fill;
  ASSERT_EQ(
      bad_fill.Map(std::move(bad_fill_vmo), 0, kBlockSize - 1, ZX_VM_PERM_READ | ZX_VM_PERM_WRITE),
      ZX_OK);
  EXPECT_EQ(Unsparse(src, partition_io, "super", bad_fill, nullptr).status_value(),
            ZX_ERR_INVALID_ARGS);
}

TEST_F(SparseFormatPartitionIoTest, RejectsSourceVmoWithoutDuplicateRight) {
  fake_paver().set_partition_io_supported(true);
  fake_paver().SetPartitionData("super", std::vector<uint8_t>(kBlockSize, 0x00));
  const std::vector<uint8_t> sparse = MakeSingleBlockRawSparse();
  fzl::OwnedVmoMapper fill_buffer = MakeFillBuffer();
  auto partition_io = OpenPartitionIo();

  zx::vmo raw_vmo;
  ASSERT_EQ(zx::vmo::create(sparse.size(), 0, &raw_vmo), ZX_OK);
  ASSERT_EQ(raw_vmo.write(sparse.data(), 0, sparse.size()), ZX_OK);
  zx::vmo no_dup_vmo;
  ASSERT_EQ(raw_vmo.replace((ZX_RIGHTS_BASIC & ~ZX_RIGHT_DUPLICATE) | ZX_RIGHT_READ | ZX_RIGHT_MAP,
                            &no_dup_vmo),
            ZX_OK);
  fzl::OwnedVmoMapper no_dup_src;
  ASSERT_EQ(no_dup_src.Map(std::move(no_dup_vmo), 0, sparse.size(), ZX_VM_PERM_READ), ZX_OK);
  EXPECT_EQ(Unsparse(no_dup_src, partition_io, "super", fill_buffer, nullptr).status_value(),
            ZX_ERR_ACCESS_DENIED);
}

TEST_F(SparseFormatPartitionIoTest, ResparsedMultiPartRetainsTrailingAndRefillsDistinctBuffer) {
  fake_paver().set_partition_io_supported(true);
  constexpr uint8_t kSentinel = 0xee;
  fake_paver().SetPartitionData("super", std::vector<uint8_t>(5 * kBlockSize, kSentinel));
  auto partition_io = OpenPartitionIo();

  const std::vector<uint8_t> raw1(kBlockSize, 0x11);
  const std::vector<uint8_t> raw2(kBlockSize, 0x22);
  const std::vector<uint8_t> part1 =
      SparseImageBuilder(kBlockSize).RawChunk(raw1).FillChunk(1, 0x33).SkipChunk(3).Build();
  const std::vector<uint8_t> part2 = SparseImageBuilder(kBlockSize)
                                         .SkipChunk(2)
                                         .FillChunk(1, 0x33)
                                         .RawChunk(raw2)
                                         .SkipChunk(1)
                                         .Build();

  // Fill buffer larger than the 1-block fill chunk exercises `sparse_write_fill`'s remainder path.
  fzl::OwnedVmoMapper fill1;
  ASSERT_EQ(fill1.CreateAndMap(2 * kBlockSize, "sparse-test-fill-1"), ZX_OK);
  fzl::OwnedVmoMapper src1 = MakeMappedVmo(part1);
  ASSERT_TRUE(Unsparse(src1, partition_io, "super", fill1, nullptr).is_ok());

  std::vector<uint8_t> after_part1;
  after_part1.reserve(5 * kBlockSize);
  after_part1.insert(after_part1.end(), raw1.begin(), raw1.end());
  after_part1.insert(after_part1.end(), kBlockSize, 0x33);
  after_part1.insert(after_part1.end(), 3 * kBlockSize, kSentinel);
  EXPECT_EQ(fake_paver().GetPartitionData("super"), after_part1);

  // Distinct fill buffer whose first 4 bytes already match the previous fill word (0x33333333)
  // while trailing bytes hold stale data; must still be refilled rather than reusing cached state.
  fzl::OwnedVmoMapper fill2;
  ASSERT_EQ(fill2.CreateAndMap(kBlockSize, "sparse-test-fill-2"), ZX_OK);
  std::memset(fill2.start(), 0xaa, kBlockSize);
  std::memset(fill2.start(), 0x33, sizeof(uint32_t));
  fzl::OwnedVmoMapper src2 = MakeMappedVmo(part2);
  ASSERT_TRUE(Unsparse(src2, partition_io, "super", fill2, nullptr).is_ok());

  std::vector<uint8_t> expected;
  expected.reserve(5 * kBlockSize);
  expected.insert(expected.end(), raw1.begin(), raw1.end());
  expected.insert(expected.end(), 2 * kBlockSize, 0x33);
  expected.insert(expected.end(), raw2.begin(), raw2.end());
  expected.insert(expected.end(), kBlockSize, kSentinel);
  EXPECT_EQ(fake_paver().GetPartitionData("super"), expected);
}

}  // namespace
}  // namespace fastboot
