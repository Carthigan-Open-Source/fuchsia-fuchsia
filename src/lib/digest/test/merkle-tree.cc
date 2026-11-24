// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/lib/digest/merkle-tree.h"

#include <stdlib.h>
#include <string.h>
#include <zircon/assert.h>
#include <zircon/status.h>

#include <algorithm>
#include <iterator>
#include <memory>
#include <string>
#include <tuple>

#include <fbl/alloc_checker.h>
#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/digest/digest.h"
#include "src/lib/digest/hash-list.h"
#include "src/lib/digest/node-digest.h"
#include "src/lib/testing/predicates/status.h"

namespace digest {
namespace {

using ::testing::Combine;
using ::testing::ElementsAreArray;
using ::testing::Not;
using ::testing::TestParamInfo;
using ::testing::TestWithParam;
using ::testing::ValuesIn;

// The MerkleTree tests below are naturally sensitive to the shape of the Merkle
// tree. These determine those sizes in a consistent way.
const uint64_t kNodeSize = kDefaultNodeSize;
const uint64_t kDigestsPerNode = kNodeSize / kSha256Length;
const uint64_t kSmallNodeSize = kMinNodeSize;
const uint64_t kLargeNodeSize = kDefaultNodeSize * 2;

struct TreeParam {
  size_t data_len;
  size_t node_size;
  size_t tree_len;
  bool use_compact_format;
  const char *digest;
};

// The hard-coded trees used for testing were created by using sha256sum on
// files generated using echo -ne, dd, and xxd
struct TestData {
  size_t data_len;
  size_t node_size;
  size_t padded_tree_len;
  size_t compact_tree_len;
  const char *digest;
  const char *description;
};

constexpr TestData kDataLen0 = {
    .data_len = 0,
    .node_size = kNodeSize,
    .padded_tree_len = 0,
    .compact_tree_len = 0,
    .digest = "15ec7bf0b50732b49f8228e07d24365338f9e3ab994b00af08e5a3bffe55fd8b",
    .description = "DataLen0",
};
constexpr TestData kDataLen1 = {
    .data_len = 1,
    .node_size = kNodeSize,
    .padded_tree_len = 0,
    .compact_tree_len = 0,
    .digest = "0967e0f62a104d1595610d272dfab3d2fa2fe07be0eebce13ef5d79db142610e",
    .description = "DataLen1",
};
constexpr TestData kDataLenHalfNodeSize = {
    .data_len = kNodeSize / 2,
    .node_size = kNodeSize,
    .padded_tree_len = 0,
    .compact_tree_len = 0,
    .digest = "0a90612c255555469dead72c8fdc41eec06dfe04a30a1f2b7c480ff95d20c5ec",
    .description = "DataLenHalfNodeSize",
};
constexpr TestData kDataLenOneLessThanNodeSize = {
    .data_len = kNodeSize - 1,
    .node_size = kNodeSize,
    .padded_tree_len = 0,
    .compact_tree_len = 0,
    .digest = "f2abd690381bab3ce485c814d05c310b22c34a7441418b5c1a002c344a80e730",
    .description = "DataLenOneLessThanNodeSize",
};
constexpr TestData kDataLenEqualsNodeSize = {
    .data_len = kNodeSize,
    .node_size = kNodeSize,
    .padded_tree_len = 0,
    .compact_tree_len = 0,
    .digest = "68d131bc271f9c192d4f6dcd8fe61bef90004856da19d0f2f514a7f4098b0737",
    .description = "DataLenEqualsNodeSize",
};
constexpr TestData kDataLenOneMoreThanNodeSize = {
    .data_len = kNodeSize + 1,
    .node_size = kNodeSize,
    .padded_tree_len = kNodeSize,
    .compact_tree_len = kSha256Length * 2,
    .digest = "374781f7d770b6ee9c1a63e186d2d0ccdad10d6aef4fd027e82b1be5b70a2a0c",
    .description = "DataLenOneMoreThanNodeSize",
};
constexpr TestData kDataLen8TimesNodeSize = {
    .data_len = kNodeSize * 8,
    .node_size = kNodeSize,
    .padded_tree_len = kNodeSize,
    .compact_tree_len = kSha256Length * 8,
    .digest = "f75f59a944d2433bc6830ec243bfefa457704d2aed12f30539cd4f18bf1d62cf",
    .description = "DataLen8TimesNodeSize",
};
constexpr TestData kDataLenWithSecondTreeLevel = {
    .data_len = kNodeSize * (kDigestsPerNode + 1),
    .node_size = kNodeSize,
    .padded_tree_len = kNodeSize * 3,
    .compact_tree_len = kNodeSize + kSha256Length * 3,
    .digest = "7d75dfb18bfd48e03b5be4e8e9aeea2f89880cb81c1551df855e0d0a0cc59a67",
    .description = "DataLenWithSecondTreeLevel",
};
constexpr TestData kDataLen2109440 = {
    .data_len = kNodeSize * (kDigestsPerNode + 1) + (kNodeSize / 2),
    .node_size = kNodeSize,
    .padded_tree_len = kNodeSize * 3,
    .compact_tree_len = kNodeSize + kSha256Length * 4,
    .digest = "7577266aa98ce587922fdc668c186e27f3c742fb1b732737153b70ae46973e43",
    .description = "DataLen2109440",
};
constexpr TestData kDataLenWithSecondTreeLevelAndSmallNodeSize = {
    .data_len = kSmallNodeSize * (kSmallNodeSize / kSha256Length + 1),
    .node_size = kSmallNodeSize,
    .padded_tree_len = kSmallNodeSize * 3,
    .compact_tree_len = kSmallNodeSize + kSha256Length * 3,
    .digest = "971c80ba49ba3a67d20d123467ac40e4b9202c363f386aeedd9966bf669e0b2f",
    .description = "DataLenWithSecondTreeLevelAndSmallNodeSize",
};
constexpr TestData kDataLenWithSecondTreeLevelAndLargeNodeSize = {
    .data_len = kLargeNodeSize * (kLargeNodeSize / kSha256Length + 1),
    .node_size = kLargeNodeSize,
    .padded_tree_len = kLargeNodeSize * 3,
    .compact_tree_len = kLargeNodeSize + kSha256Length * 3,
    .digest = "58c4a882572b280d19cdf0d374071f3d0a7913ff2b3e0dd579a055a834395b43",
    .description = "DataLenWithSecondTreeLevelAndLargeNodeSize",
};

constexpr const TestData *kTestData[] = {
    &kDataLen0,
    &kDataLen1,
    &kDataLenHalfNodeSize,
    &kDataLenOneLessThanNodeSize,
    &kDataLenEqualsNodeSize,
    &kDataLenOneMoreThanNodeSize,
    &kDataLen8TimesNodeSize,
    &kDataLenWithSecondTreeLevel,
    &kDataLen2109440,
    &kDataLenWithSecondTreeLevelAndSmallNodeSize,
    &kDataLenWithSecondTreeLevelAndLargeNodeSize,
};

std::unique_ptr<uint8_t[]> AllocateBuffer(size_t len, int value) {
  if (len == 0) {
    return nullptr;
  }
  fbl::AllocChecker ac;
  std::unique_ptr<uint8_t[]> buffer(new (&ac) uint8_t[len]);
  ZX_ASSERT(ac.check());
  memset(buffer.get(), value, len);
  return buffer;
}

TreeParam ConvertTestDataToTreeParam(const TestData &test_data, bool use_compact_format) {
  return {
      .data_len = test_data.data_len,
      .node_size = test_data.node_size,
      .tree_len = use_compact_format ? test_data.compact_tree_len : test_data.padded_tree_len,
      .use_compact_format = use_compact_format,
      .digest = test_data.digest,
  };
}

class MerkleTreeTest : public TestWithParam<std::tuple<const TestData *, bool>> {
 public:
  static TreeParam GetTreeParam() {
    auto [test_data, use_compact_format] = GetParam();
    return ConvertTestDataToTreeParam(*test_data, use_compact_format);
  }
};

template <class MT>
void TestGetTreeLength(const TreeParam &tree_param) {
  MT mt;
  mt.SetNodeSize(tree_param.node_size);
  mt.SetUseCompactFormat(tree_param.use_compact_format);
  EXPECT_OK(mt.SetDataLength(tree_param.data_len));
  EXPECT_EQ(mt.GetTreeLength(), tree_param.tree_len);
}

TEST_P(MerkleTreeTest, MerkleTreeCreatorGetTreeLength) {
  TestGetTreeLength<MerkleTreeCreator>(GetTreeParam());
}

TEST_P(MerkleTreeTest, MerkleTreeVerifierGetTreeLength) {
  TestGetTreeLength<MerkleTreeVerifier>(GetTreeParam());
}

template <class MT>
void TestSetTree(const TreeParam &tree_param) {
  MT mt;
  mt.SetNodeSize(tree_param.node_size);
  mt.SetUseCompactFormat(tree_param.use_compact_format);
  uint8_t root[kSha256Length];
  size_t tree_len = tree_param.tree_len;
  std::unique_ptr<uint8_t[]> tree = AllocateBuffer(tree_len, 0x00);
  ASSERT_OK(mt.SetDataLength(tree_param.data_len));
  if (tree_len > 0) {
    EXPECT_STATUS(mt.SetTree(nullptr, tree_len, root, sizeof(root)), ZX_ERR_INVALID_ARGS);
    EXPECT_STATUS(mt.SetTree(tree.get(), tree_len - 1, root, sizeof(root)),
                  ZX_ERR_BUFFER_TOO_SMALL);
  }
  EXPECT_STATUS(mt.SetTree(tree.get(), tree_len, nullptr, sizeof(root)), ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(mt.SetTree(tree.get(), tree_len, root, sizeof(root) - 1), ZX_ERR_BUFFER_TOO_SMALL);
  EXPECT_OK(mt.SetTree(tree.get(), tree_len, root, sizeof(root)));
}

TEST_P(MerkleTreeTest, MerkleTreeCreatorSetTree) { TestSetTree<MerkleTreeCreator>(GetTreeParam()); }

TEST_P(MerkleTreeTest, MerkleTreeVerifierSetTree) {
  TestSetTree<MerkleTreeVerifier>(GetTreeParam());
}

TEST_P(MerkleTreeTest, Create) {
  TreeParam tree_param = GetTreeParam();
  size_t data_len = tree_param.data_len;
  std::unique_ptr<uint8_t[]> data = AllocateBuffer(data_len, 0xff);
  size_t tree_len = tree_param.tree_len;
  std::unique_ptr<uint8_t[]> tree = AllocateBuffer(tree_len, 0x00);

  Digest digest;
  ASSERT_OK(digest.Parse(tree_param.digest));

  uint8_t root[kSha256Length];
  memset(root, 0, sizeof(root));

  // Valid, added all at once
  MerkleTreeCreator creator;
  creator.SetNodeSize(tree_param.node_size);
  creator.SetUseCompactFormat(tree_param.use_compact_format);
  ASSERT_OK(creator.SetDataLength(data_len));
  ASSERT_OK(creator.SetTree(tree.get(), tree_len, root, sizeof(root)));
  EXPECT_OK(creator.Append(data.get(), data_len));
  EXPECT_THAT(root, ElementsAreArray(digest.get(), sizeof(root)));
  // Can reuse creator
  memset(root, 0, sizeof(root));
  ASSERT_OK(creator.SetDataLength(data_len));
  ASSERT_OK(creator.SetTree(tree.get(), tree_len, root, sizeof(root)));
  // Adding zero length has no effect
  EXPECT_OK(creator.Append(nullptr, 0));
  if (data_len != 0) {
    EXPECT_THAT(root, Not(ElementsAreArray(digest.get(), sizeof(root))));
    // Not enough data
    for (size_t j = 0; j < data_len - 1; ++j) {
      EXPECT_OK(creator.Append(&data[j], 1));
    }
    // Valid, added byte by byte
    EXPECT_OK(creator.Append(&data[data_len - 1], 1));
  }
  EXPECT_THAT(root, ElementsAreArray(digest.get(), sizeof(root)));
  // Adding zero length has no effect
  EXPECT_OK(creator.Append(nullptr, 0));
  EXPECT_THAT(root, ElementsAreArray(digest.get(), sizeof(root)));
  // Too much
  EXPECT_STATUS(creator.Append(data.get(), 1), ZX_ERR_INVALID_ARGS);
}

TEST_P(MerkleTreeTest, Verify) {
  srand(::testing::UnitTest::GetInstance()->random_seed());
  TreeParam tree_param = GetTreeParam();
  size_t data_len = tree_param.data_len;
  std::unique_ptr<uint8_t[]> data = AllocateBuffer(data_len, 0xff);
  size_t tree_len = tree_param.tree_len;
  std::unique_ptr<uint8_t[]> tree = AllocateBuffer(tree_len, 0x00);

  Digest digest;
  ASSERT_OK(digest.Parse(tree_param.digest));

  uint8_t root[kSha256Length];
  MerkleTreeCreator creator;
  creator.SetNodeSize(tree_param.node_size);
  creator.SetUseCompactFormat(tree_param.use_compact_format);
  ASSERT_OK(creator.SetDataLength(data_len));
  ASSERT_OK(creator.SetTree(tree.get(), tree_len, root, sizeof(root)));
  ASSERT_OK(creator.Append(data.get(), data_len));
  // Verify all
  MerkleTreeVerifier verifier;
  verifier.SetNodeSize(tree_param.node_size);
  verifier.SetUseCompactFormat(tree_param.use_compact_format);
  EXPECT_OK(verifier.SetDataLength(data_len));
  EXPECT_OK(verifier.SetTree(tree.get(), tree_len, root, sizeof(root)));
  EXPECT_OK(verifier.Verify(data.get(), data_len, 0));
  // Empty range is trivially true
  EXPECT_OK(verifier.Verify(nullptr, 0, 0));
  // Flip a byte in the root
  size_t flip = rand() % sizeof(root);
  root[flip] ^= 0xff;
  EXPECT_STATUS(verifier.Verify(data.get(), data_len, 0), ZX_ERR_IO_DATA_INTEGRITY);
  root[flip] ^= 0xff;
  // Flip a byte in the tree
  if (tree_len > 0) {
    flip = rand() % tree_len;
    tree[flip] ^= 0xff;
    EXPECT_STATUS(verifier.Verify(data.get(), data_len, 0), ZX_ERR_IO_DATA_INTEGRITY);
    tree[flip] ^= 0xff;
  }

  for (size_t data_off = 0; data_off < data_len; data_off += tree_param.node_size) {
    // Unaligned ( +2 doesn't line up with any node boundaries or data ends in the tree params)
    uint8_t *buf = &data[data_off];
    size_t buf_len = std::min(data_len - data_off, tree_param.node_size);
    EXPECT_STATUS(verifier.Verify(buf, buf_len + 2, data_off), ZX_ERR_INVALID_ARGS);
    // Verify each node
    EXPECT_OK(verifier.Verify(buf, buf_len, data_off));
    // Flip a byte in the root
    flip = rand() % sizeof(root);
    root[flip] ^= 0xff;
    EXPECT_STATUS(verifier.Verify(buf, buf_len, data_off), ZX_ERR_IO_DATA_INTEGRITY);
    root[flip] ^= 0xff;
  }
  // Flip a byte in data; (statically) verify only that node fails
  if (data_len != 0) {
    flip = rand() % data_len;
    data[flip] ^= 0xff;
    size_t data_off = flip;
    size_t buf_len = 1;
    EXPECT_OK(verifier.Align(&data_off, &buf_len));
    uint8_t *buf = &data[data_off];
    const uint8_t *after = buf + buf_len;
    size_t after_off = data_off + buf_len;
    size_t after_len = data_len - after_off;
    EXPECT_OK(verifier.Verify(data.get(), data_off, 0));
    EXPECT_STATUS(verifier.Verify(buf, buf_len, data_off), ZX_ERR_IO_DATA_INTEGRITY);
    EXPECT_OK(verifier.Verify(after, after_len, after_off));
    data[flip] ^= 0xff;
  }
}

TEST_P(MerkleTreeTest, CalculateMerkleTreeSize) {
  TreeParam tree_param = GetTreeParam();
  EXPECT_EQ(CalculateMerkleTreeSize(tree_param.data_len, tree_param.node_size,
                                    tree_param.use_compact_format)
                .value(),
            tree_param.tree_len);
}

TEST(MerkleTreeCalculationTest, CalculateMerkleTreeSizeError) {
  // Invalid node size
  EXPECT_EQ(CalculateMerkleTreeSize(100, 0, false).status_value(), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(CalculateMerkleTreeSize(100, 3, false).status_value(), ZX_ERR_INVALID_ARGS);

  // Overflow
  EXPECT_EQ(CalculateMerkleTreeSize(std::numeric_limits<size_t>::max(), kDefaultNodeSize, false)
                .status_value(),
            ZX_ERR_OUT_OF_RANGE);
  EXPECT_EQ(CalculateMerkleTreeSize(std::numeric_limits<size_t>::max(), kDefaultNodeSize, true)
                .status_value(),
            ZX_ERR_OUT_OF_RANGE);
}

class MerkleTreeStaticMethodsTest : public TestWithParam<const TestData *> {
 public:
  static TreeParam GetTreeParam() { return ConvertTestDataToTreeParam(*GetParam(), false); }
};

TEST_P(MerkleTreeStaticMethodsTest, Create) {
  TreeParam tree_param = GetTreeParam();
  size_t data_len = tree_param.data_len;
  std::unique_ptr<uint8_t[]> data = AllocateBuffer(data_len, 0xff);
  size_t tree_len;
  std::unique_ptr<uint8_t[]> tree;
  Digest root;
  EXPECT_OK(MerkleTreeCreator::Create(data.get(), data_len, &tree, &tree_len, &root));
  EXPECT_EQ(tree_len, tree_param.tree_len);
  EXPECT_EQ(root.ToString(), tree_param.digest);
}

TEST_P(MerkleTreeStaticMethodsTest, Verify) {
  srand(::testing::UnitTest::GetInstance()->random_seed());
  TreeParam tree_param = GetTreeParam();
  size_t data_len = tree_param.data_len;
  std::unique_ptr<uint8_t[]> data = AllocateBuffer(data_len, 0xff);
  size_t tree_len;
  std::unique_ptr<uint8_t[]> tree;
  Digest root;
  EXPECT_OK(MerkleTreeCreator::Create(data.get(), data_len, &tree, &tree_len, &root));
  EXPECT_OK(MerkleTreeVerifier::Verify(data.get(), data_len, /*data_off=*/0, data_len, tree.get(),
                                       tree_len, root));
  if (data_len > 0) {
    // Flip some bits in the data.
    size_t flip = rand() % data_len;
    data.get()[flip] ^= 0xff;
    EXPECT_STATUS(MerkleTreeVerifier::Verify(data.get(), data_len, /*data_off=*/0, data_len,
                                             tree.get(), tree_len, root),
                  ZX_ERR_IO_DATA_INTEGRITY);
    data.get()[flip] ^= 0xff;
  }
  if (tree_len > 0) {
    // Flip some bits in the tree.
    size_t flip = rand() % tree_len;
    tree.get()[flip] ^= 0xff;
    EXPECT_STATUS(MerkleTreeVerifier::Verify(data.get(), data_len, /*data_off=*/0, data_len,
                                             tree.get(), tree_len, root),
                  ZX_ERR_IO_DATA_INTEGRITY);
    tree.get()[flip] ^= 0xff;
  }
  // Flip some bits in the root
  uint8_t flipped_root[kSha256Length];
  root.CopyTo(flipped_root);
  flipped_root[rand() % kSha256Length] ^= 0xff;
  Digest flipped_root_digest(flipped_root);
  EXPECT_STATUS(MerkleTreeVerifier::Verify(data.get(), data_len, /*data_off=*/0, data_len,
                                           tree.get(), tree_len, flipped_root_digest),
                ZX_ERR_IO_DATA_INTEGRITY);
}

std::string TestParamName(const TestParamInfo<std::tuple<const TestData *, bool>> &param) {
  auto [test_data, use_compact_format] = param.param;
  std::string test_name = test_data->description;
  if (use_compact_format) {
    test_name += "Compact";
  }
  return test_name;
}

std::vector<const TestData *> TestDataForStaticMethodsTests() {
  std::vector<const TestData *> test_data;
  std::copy_if(std::begin(kTestData), std::end(kTestData), std::back_inserter(test_data),
               [](const TestData *data) { return data->node_size == kDefaultNodeSize; });
  return test_data;
}

INSTANTIATE_TEST_SUITE_P(/*no prefix*/, MerkleTreeTest,
                         Combine(ValuesIn(kTestData), testing::Bool()), TestParamName);

INSTANTIATE_TEST_SUITE_P(/*no prefix*/, MerkleTreeStaticMethodsTest,
                         ValuesIn(TestDataForStaticMethodsTests()),
                         [](const TestParamInfo<const TestData *> &param) {
                           return param.param->description;
                         });

struct CarryBoundaryCase {
  size_t data_len;
  const char *digest;
  const char *description;
};

// Streaming 0xAB-byte test cases around the 65,281..=65,535 leaf-block carry
// window, matching `AB_BLOCK` in //src/sys/pkg/lib/fuchsia-merkle. Streamed
// block-by-block to avoid allocating ~512 MiB of leaf data on the heap.
constexpr CarryBoundaryCase kCarryBoundaryCases[] = {
    {
        .data_len = kNodeSize * kDigestsPerNode * (kDigestsPerNode - 1),
        .digest = "a68780a9adba83fdc1180732d974ca73a56b41629b84ee8f6046767348c2356a",
        .description = "DataLen534773760",
    },
    {
        .data_len = (kNodeSize * kDigestsPerNode * (kDigestsPerNode - 1)) + 1,
        .digest = "966a09567323e8d368ca25d55e797ef887cd14a1eafaba57b7cafe80d458a7b1",
        .description = "DataLen534773761",
    },
    {
        .data_len = kNodeSize * ((kDigestsPerNode * kDigestsPerNode) - 1),
        .digest = "da4fc0125b29f5b652f66f545238dbed714f997c6dba9d823e9f9f41580cb784",
        .description = "DataLen536862720",
    },
    {
        .data_len = (kNodeSize * kDigestsPerNode * kDigestsPerNode) - 1,
        .digest = "799bb12a5f633f9949f4619e4e0af447c980f895e7261521abf69a2dba67ce9e",
        .description = "DataLen536870911",
    },
};

class MerkleTreeCarryBoundaryTest : public TestWithParam<std::tuple<CarryBoundaryCase, bool>> {};

TEST_P(MerkleTreeCarryBoundaryTest, CreateAndVerify) {
  const auto &[test_case, use_compact_format] = GetParam();
  const size_t node_size = static_cast<size_t>(kNodeSize);
  std::unique_ptr<uint8_t[]> block = AllocateBuffer(node_size, 0xab);
  std::unique_ptr<uint8_t[]> tree;
  uint8_t root[kSha256Length] = {};

  MerkleTreeCreator creator;
  creator.SetNodeSize(node_size);
  creator.SetUseCompactFormat(use_compact_format);
  ASSERT_OK(creator.SetDataLength(test_case.data_len));

  size_t tree_len = creator.GetTreeLength();
  tree = AllocateBuffer(tree_len, 0x00);
  ASSERT_OK(creator.SetTree(tree.get(), tree_len, root, sizeof(root)));

  size_t remaining = test_case.data_len;
  while (remaining > 0) {
    size_t chunk = std::min(remaining, node_size);
    ASSERT_OK(creator.Append(block.get(), chunk));
    remaining -= chunk;
  }

  Digest expected;
  ASSERT_OK(expected.Parse(test_case.digest));
  EXPECT_THAT(root, ElementsAreArray(expected.get(), sizeof(root)));

  MerkleTreeVerifier verifier;
  verifier.SetNodeSize(node_size);
  verifier.SetUseCompactFormat(use_compact_format);
  ASSERT_OK(verifier.SetDataLength(test_case.data_len));
  ASSERT_OK(verifier.SetTree(tree.get(), tree_len, root, sizeof(root)));
  EXPECT_OK(verifier.Verify(block.get(), node_size, 0));

  size_t last_block_off = ((test_case.data_len - 1) / node_size) * node_size;
  size_t last_block_len = test_case.data_len - last_block_off;
  EXPECT_OK(verifier.Verify(block.get(), last_block_len, last_block_off));

  root[0] ^= 0xffU;
  EXPECT_STATUS(verifier.Verify(block.get(), last_block_len, last_block_off),
                ZX_ERR_IO_DATA_INTEGRITY);
  root[0] ^= 0xffU;

  block[0] ^= 0xffU;
  EXPECT_STATUS(verifier.Verify(block.get(), last_block_len, last_block_off),
                ZX_ERR_IO_DATA_INTEGRITY);
}

std::string CarryBoundaryTestParamName(
    const TestParamInfo<std::tuple<CarryBoundaryCase, bool>> &param) {
  const auto &[test_case, use_compact_format] = param.param;
  std::string name = test_case.description;
  if (use_compact_format) {
    name += "Compact";
  }
  return name;
}

INSTANTIATE_TEST_SUITE_P(/*no prefix*/, MerkleTreeCarryBoundaryTest,
                         Combine(ValuesIn(kCarryBoundaryCases), testing::Bool()),
                         CarryBoundaryTestParamName);

TEST(MerkleTreeVerificationEdgeCasesTest, EmptySliceAndNonFinalUnalignedVerification) {
  const size_t node_size = static_cast<size_t>(kNodeSize);

  // Zero-digest lists are rejected even for the 0-byte empty blob.
  HashListVerifier hash_list_verifier;
  ASSERT_OK(hash_list_verifier.SetNodeSize(node_size));
  ASSERT_OK(hash_list_verifier.SetDataLength(0));
  uint8_t dummy_list[kSha256Length] = {};
  EXPECT_STATUS(hash_list_verifier.SetList(dummy_list, 0), ZX_ERR_BUFFER_TOO_SMALL);

  MerkleTreeVerifier empty_verifier;
  empty_verifier.SetNodeSize(node_size);
  ASSERT_OK(empty_verifier.SetDataLength(0));
  uint8_t empty_root_buf[kSha256Length] = {};
  EXPECT_STATUS(empty_verifier.SetTree(nullptr, 0, empty_root_buf, 0), ZX_ERR_BUFFER_TOO_SMALL);

  Digest canonical_empty_root;
  ASSERT_OK(canonical_empty_root.Parse(kDataLen0.digest));
  EXPECT_OK(
      MerkleTreeVerifier::Verify(nullptr, 0, 0, /*data_len=*/0, nullptr, 0, canonical_empty_root));

  // Whole-blob verification of 0 bytes (`data_len = 0`) against any non-empty blob's root must fail
  // with `ZX_ERR_IO_DATA_INTEGRITY`. (Note: when `SetDataLength(size)` is configured with
  // `size > 0`, C++ treats `Verify(nullptr, 0, aligned_off)` as a trivial 0-byte subrange read,
  // whereas Rust `MerkleVerifier` has no `SetDataLength` step and must reject empty slices on all
  // non-empty blobs.)
  for (const size_t size : {size_t{1}, node_size, node_size * 2, (node_size * 2) + 20}) {
    std::unique_ptr<uint8_t[]> blob = AllocateBuffer(size, 0xab);
    std::unique_ptr<uint8_t[]> tree;
    size_t tree_len = 0;
    Digest non_empty_root;
    ASSERT_OK(MerkleTreeCreator::Create(blob.get(), size, &tree, &tree_len, &non_empty_root));
    EXPECT_STATUS(
        MerkleTreeVerifier::Verify(nullptr, 0, 0, /*data_len=*/0, nullptr, 0, non_empty_root),
        ZX_ERR_IO_DATA_INTEGRITY);
    EXPECT_STATUS(MerkleTreeVerifier::Verify(nullptr, 0, 0, /*data_len=*/0, tree.get(), tree_len,
                                             non_empty_root),
                  ZX_ERR_IO_DATA_INTEGRITY);
  }

  // Non-final unaligned slice lengths must be rejected with `ZX_ERR_INVALID_ARGS`, even if leaf 0
  // and the root are forged from the short slice.
  const size_t multi_block_len = (node_size * 2) + 20;
  std::unique_ptr<uint8_t[]> data = AllocateBuffer(multi_block_len, 0xab);
  for (const bool use_compact_format : {false, true}) {
    MerkleTreeCreator creator;
    creator.SetNodeSize(node_size);
    creator.SetUseCompactFormat(use_compact_format);
    ASSERT_OK(creator.SetDataLength(multi_block_len));
    const size_t tree_len = creator.GetTreeLength();
    ASSERT_GE(tree_len, kSha256Length);
    std::unique_ptr<uint8_t[]> tree = AllocateBuffer(tree_len, 0x00);
    uint8_t root[kSha256Length] = {};
    ASSERT_OK(creator.SetTree(tree.get(), tree_len, root, sizeof(root)));
    ASSERT_OK(creator.Append(data.get(), multi_block_len));

    MerkleTreeVerifier verifier;
    verifier.SetNodeSize(node_size);
    verifier.SetUseCompactFormat(use_compact_format);
    ASSERT_OK(verifier.SetDataLength(multi_block_len));
    ASSERT_OK(verifier.SetTree(tree.get(), tree_len, root, sizeof(root)));
    EXPECT_STATUS(verifier.Verify(data.get(), 100, 0), ZX_ERR_INVALID_ARGS);
    EXPECT_STATUS(verifier.Verify(data.get(), node_size + 1, 0), ZX_ERR_INVALID_ARGS);
    EXPECT_STATUS(verifier.Verify(data.get() + node_size, 100, node_size), ZX_ERR_INVALID_ARGS);

    std::unique_ptr<uint8_t[]> forged_tree = AllocateBuffer(tree_len, 0x00);
    memcpy(forged_tree.get(), tree.get(), tree_len);
    NodeDigest short_leaf;
    ASSERT_OK(short_leaf.SetNodeSize(node_size));
    ASSERT_OK(short_leaf.Reset(0, 100));
    ASSERT_EQ(short_leaf.Append(data.get(), 100), 100u);
    short_leaf.get().CopyTo(forged_tree.get(), kSha256Length);

    HashListCreator level1_creator;
    level1_creator.SetNodeId(1);
    ASSERT_OK(level1_creator.SetNodeSize(node_size));
    level1_creator.SetPadDataToNodeSize(use_compact_format);
    ASSERT_OK(level1_creator.SetDataLength(tree_len));
    uint8_t forged_root[kSha256Length] = {};
    ASSERT_OK(level1_creator.SetList(forged_root, sizeof(forged_root)));
    ASSERT_OK(level1_creator.Append(forged_tree.get(), tree_len));

    MerkleTreeVerifier forged_verifier;
    forged_verifier.SetNodeSize(node_size);
    forged_verifier.SetUseCompactFormat(use_compact_format);
    ASSERT_OK(forged_verifier.SetDataLength(multi_block_len));
    ASSERT_OK(
        forged_verifier.SetTree(forged_tree.get(), tree_len, forged_root, sizeof(forged_root)));
    EXPECT_OK(forged_verifier.Verify(data.get() + node_size, node_size, node_size));
    EXPECT_STATUS(forged_verifier.Verify(data.get(), 100, 0), ZX_ERR_INVALID_ARGS);
  }
}

}  // namespace
}  // namespace digest
