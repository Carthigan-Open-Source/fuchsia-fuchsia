// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/flatland/transform_graph.h"

#include <lib/syslog/cpp/macros.h>

#include <array>
#include <memory_resource>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

using flatland::TransformGraph;
using flatland::TransformHandle;

namespace {

constexpr uint64_t kTreeRootIndex = 0;
constexpr uint64_t kNumTreeTransforms = 7;
constexpr uint64_t kLongIterationLength = 1000;

// This is a list of edges that form a filled binary tree three levels deep.
//
//       0
//     /   \
//    1     4
//   / \   / \
//  2   3 5   6
static constexpr std::pair<uint64_t, uint64_t> kTreeGraphEdges[] = {{0, 1}, {0, 4}, {1, 2},
                                                                    {1, 3}, {4, 5}, {4, 6}};

template <int size>
std::array<TransformHandle, size> CreateTransforms(TransformGraph& graph) {
  std::array<TransformHandle, size> transforms;

  for (auto& t : transforms) {
    t = graph.CreateTransform();
  }

  return transforms;
}

using TreeTransforms = std::array<TransformHandle, kNumTreeTransforms>;

TreeTransforms CreateTree(TransformGraph& graph) {
  TreeTransforms transforms = CreateTransforms<kNumTreeTransforms>(graph);

  for (auto edge : kTreeGraphEdges) {
    graph.AddChild(transforms[edge.first], transforms[edge.second]);
  }

  return transforms;
}

bool IsValidTopologicalSort(const TreeTransforms& transforms,
                            const TransformGraph::TopologyVector& vector) {
  static constexpr uint64_t kTreeChildCounts[] = {2, 2, 0, 0, 2, 0, 0};

  bool valid = true;

  valid &= vector.size() == kNumTreeTransforms;
  for (uint64_t i = 0; i < kNumTreeTransforms; ++i) {
    valid &= vector[i].handle == transforms[i];
    valid &= vector[i].child_count == kTreeChildCounts[i];
  }

  return valid;
}

}  // namespace

namespace flatland {
namespace test {

TEST(TransformGraphTest, CreationAndDestruction) {
  TransformGraph graph;
  auto t1 = graph.CreateTransform();
  auto t2 = graph.CreateTransform();
  EXPECT_NE(t1, t2);
  EXPECT_TRUE(graph.ReleaseTransform(t1));
  // Releasing the same transform a second time should not succeed.
  EXPECT_FALSE(graph.ReleaseTransform(t1));
  EXPECT_TRUE(graph.ReleaseTransform(t2));
}

TEST(TransformGraphTest, ComputeAndCleanupOneTree) {
  TransformGraph graph;

  // Create a tree.
  auto tree = CreateTree(graph);

  // Topologically sort it and confirm that we get back a valid sorting.
  auto data = graph.ComputeAndCleanup(tree[kTreeRootIndex], kLongIterationLength);
  EXPECT_TRUE(IsValidTopologicalSort(tree, data.sorted_transforms));
  EXPECT_TRUE(data.dead_transforms.empty());
  EXPECT_TRUE(data.cyclical_edges.empty());

  // Release all children, keeping the top node alive, and re-confirm.
  for (uint64_t i = 1; i < kNumTreeTransforms; ++i) {
    EXPECT_TRUE(graph.ReleaseTransform(tree[i]));
  }
  data = graph.ComputeAndCleanup(tree[kTreeRootIndex], kLongIterationLength);
  EXPECT_TRUE(IsValidTopologicalSort(tree, data.sorted_transforms));
  EXPECT_TRUE(data.dead_transforms.empty());
  EXPECT_TRUE(data.cyclical_edges.empty());

  // Create a new node, release the root of the tree.
  auto new_root = graph.CreateTransform();
  graph.ReleaseTransform(tree[kTreeRootIndex]);

  // Confirm that all tree nodes appear in the dead transform list.
  data = graph.ComputeAndCleanup(new_root, kLongIterationLength);
  EXPECT_EQ(data.dead_transforms.size(), kNumTreeTransforms);
  for (auto transform : tree) {
    auto iter = data.dead_transforms.find(transform);
    EXPECT_NE(iter, data.dead_transforms.end());
    data.dead_transforms.erase(iter);
  }
}

TEST(TransformGraphTest, ComputeAndCleanupMultiTree) {
  TransformGraph graph;

  static constexpr uint64_t kNumTrees = 3;
  static constexpr uint64_t kErasedTree = 0;
  TreeTransforms trees[kNumTrees];

  // Create three trees, releasing all but the root nodes.
  for (auto& tree : trees) {
    tree = CreateTree(graph);
    for (uint64_t i = 1; i < kNumTreeTransforms; ++i) {
      graph.ReleaseTransform(tree[i]);
    }
  }

  // Confirm that all trees are valid.
  for (auto& tree : trees) {
    auto root = tree[kTreeRootIndex];
    auto data = graph.ComputeAndCleanup(root, kLongIterationLength);
    EXPECT_TRUE(IsValidTopologicalSort(tree, data.sorted_transforms));
  }

  // Release one of the trees.
  graph.ReleaseTransform(trees[kErasedTree][kTreeRootIndex]);

  // Confirm that all remaining trees are valid, and that the erased tree's transforms appear in the
  // dead transform list.
  for (uint64_t i = 1; i < kNumTrees; ++i) {
    auto root = trees[i][kTreeRootIndex];
    auto data = graph.ComputeAndCleanup(root, kLongIterationLength);
    EXPECT_TRUE(IsValidTopologicalSort(trees[i], data.sorted_transforms));
    if (i == 1) {
      EXPECT_EQ(data.dead_transforms.size(), kNumTreeTransforms);
      for (auto transform : trees[kErasedTree]) {
        auto iter = data.dead_transforms.find(transform);
        EXPECT_NE(iter, data.dead_transforms.end());
        data.dead_transforms.erase(iter);
      }
    }
  }
}

TEST(TransformGraphTest, ComputeAndCleanupMultiParent) {
  TransformGraph graph;

  static constexpr uint64_t kNumTransforms = 3;
  auto transforms = CreateTransforms<kNumTransforms>(graph);

  graph.AddChild(transforms[0], transforms[2]);
  graph.AddChild(transforms[1], transforms[2]);
  graph.ReleaseTransform(transforms[2]);

  // Transform 2 should be kept alive from child links, no matter where we traverse from.
  auto data = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
  EXPECT_EQ(data.dead_transforms.size(), 0u);
  data = graph.ComputeAndCleanup(transforms[1], kLongIterationLength);
  EXPECT_EQ(data.dead_transforms.size(), 0u);

  graph.RemoveChild(transforms[0], transforms[2]);

  // Transform 2 should still be alive, even if we ask for data rooted from the unlinked parent.
  data = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
  EXPECT_EQ(data.dead_transforms.size(), 0u);
  data = graph.ComputeAndCleanup(transforms[1], kLongIterationLength);
  EXPECT_EQ(data.dead_transforms.size(), 0u);

  graph.RemoveChild(transforms[1], transforms[2]);

  // Transform 2 should be cleaned up.
  data = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
  ASSERT_EQ(data.dead_transforms.size(), 1u);
  EXPECT_TRUE(data.dead_transforms.contains(transforms[2]));
}

TEST(TransformGraphTest, CycleDetection) {
  TransformGraph graph;

  static constexpr uint64_t kNumTransforms = 5;
  static constexpr uint64_t kExpectedChildCounts[] = {1, 1, 1, 1, 0};

  auto transforms = CreateTransforms<kNumTransforms>(graph);

  for (uint64_t i = 0; i < kNumTransforms - 1; ++i) {
    graph.AddChild(transforms[i], transforms[i + 1]);
  }

  auto data = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
  for (uint64_t i = 0; i < kNumTransforms; ++i) {
    EXPECT_EQ(data.sorted_transforms[i].handle, transforms[i]);
    EXPECT_EQ(data.sorted_transforms[i].child_count, kExpectedChildCounts[i]);
  }
  EXPECT_TRUE(data.cyclical_edges.empty());

  // Insert an indirect cycle.
  graph.AddChild(transforms[3], transforms[1]);

  data = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
  EXPECT_EQ(data.cyclical_edges.size(), 1u);
  auto iter = data.cyclical_edges.find(transforms[3]);
  EXPECT_NE(iter, data.cyclical_edges.end());
  EXPECT_EQ(iter->second, transforms[1]);

  // Insert a direct cycle.
  graph.AddChild(transforms[1], transforms[0]);
  data = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
  EXPECT_EQ(data.cyclical_edges.size(), 2u);

  // Cyclical edges includes the 3->1 edge
  iter = data.cyclical_edges.find(transforms[3]);
  EXPECT_NE(iter, data.cyclical_edges.end());
  EXPECT_EQ(iter->second, transforms[1]);

  // Cyclical edges includes the 1->0 edge
  iter = data.cyclical_edges.find(transforms[1]);
  EXPECT_NE(iter, data.cyclical_edges.end());
  EXPECT_EQ(iter->second, transforms[0]);
}

TEST(TransformGraphTest, ClearOperations) {
  TransformGraph graph;

  static constexpr uint64_t kNumTransforms = 3;
  auto transforms = CreateTransforms<kNumTransforms>(graph);

  // Adding children the first time is allowed.
  EXPECT_TRUE(graph.AddChild(transforms[0], transforms[1]));
  EXPECT_TRUE(graph.AddChild(transforms[0], transforms[2]));

  // Adding children the second time is invalid.
  EXPECT_FALSE(graph.AddChild(transforms[0], transforms[1]));
  EXPECT_FALSE(graph.AddChild(transforms[0], transforms[2]));

  // This test relies on previous topological tests for validity, and only checks that the length of
  // the returned vector is as expected.
  auto data = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
  EXPECT_EQ(data.sorted_transforms.size(), 3u);

  // Clearing the children only removes the child edges. All three handles are still valid.
  graph.ClearChildren(transforms[0]);
  data = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
  EXPECT_EQ(data.sorted_transforms.size(), 1u);
  EXPECT_TRUE(data.dead_transforms.empty());

  // Adding children after clearing is allowed.
  EXPECT_TRUE(graph.AddChild(transforms[0], transforms[1]));
  EXPECT_TRUE(graph.AddChild(transforms[0], transforms[2]));

  data = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
  EXPECT_EQ(data.sorted_transforms.size(), 3u);

  // The handle passed into Clear is retained, but all of its state is removed.
  graph.ResetGraph(transforms[0]);
  data = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
  EXPECT_EQ(data.sorted_transforms.size(), 1u);
  EXPECT_EQ(data.dead_transforms.size(), 2u);

  // Old children no longer exist.
  EXPECT_FALSE(graph.RemoveChild(transforms[0], transforms[1]));
  EXPECT_FALSE(graph.RemoveChild(transforms[0], transforms[2]));

  // New children can be created.
  auto new_handle = graph.CreateTransform();
  EXPECT_TRUE(graph.AddChild(transforms[0], new_handle));
}

TEST(TransformGraphTest, IterationTestTooManyHandles) {
  TransformGraph graph;

  static constexpr uint64_t kNumTransforms = 10;
  static constexpr uint64_t kShortIterationLength = 5;

  auto transforms = CreateTransforms<kNumTransforms>(graph);

  auto good_data = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
  EXPECT_LE(good_data.iterations, kLongIterationLength);
  ASSERT_EQ(good_data.sorted_transforms.size(), 1u);
  EXPECT_EQ(good_data.sorted_transforms[0].handle, transforms[0]);
  EXPECT_EQ(good_data.dead_transforms.size(), 0u);

  auto bad_data = graph.ComputeAndCleanup(transforms[0], kShortIterationLength);
  EXPECT_GE(bad_data.iterations, kShortIterationLength);

  // The rest of this test shows that we can escape an 'invalid' graph by calling ResetGraph().
  graph.ResetGraph(transforms[0]);

  good_data = graph.ComputeAndCleanup(transforms[0], kShortIterationLength);
  // This is an indirect way to confirm that there is only a single transform in the working set.
  // One iteration to traverse transforms[0]; transforms[0] is in the working set but skipped since
  // it is already visited.
  EXPECT_EQ(good_data.iterations, 1u);
  EXPECT_EQ(good_data.sorted_transforms.size(), 1u);

  // This is an indirect way to confirm that transforms[0] and the new_transform are in the
  // working set.
  auto new_transform = graph.CreateTransform();
  EXPECT_TRUE(graph.AddChild(transforms[0], new_transform));
  EXPECT_TRUE(graph.AddChild(new_transform, transforms[0]));
}

TEST(TransformGraphTest, IterationTestTooManyPathsToChildren) {
  TransformGraph graph;

  static constexpr uint64_t kNumTransforms = 10;
  static constexpr uint64_t kChainDepth = 7;

  auto transforms = CreateTransforms<kNumTransforms>(graph);

  // Create a single-linked chain seven transforms deep.
  for (uint64_t i = 0; i < kChainDepth - 1; ++i) {
    graph.AddChild(transforms[i], transforms[i + 1]);
  }

  auto good_data = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
  // Since visited nodes are skipped during the working set traversal, the total iterations are
  // exactly the number of unique transforms visited (kNumTransforms).
  EXPECT_EQ(good_data.iterations, kNumTransforms);
  EXPECT_EQ(good_data.sorted_transforms.size(), kChainDepth);
  EXPECT_EQ(good_data.dead_transforms.size(), 0u);

  for (uint64_t i = 0; i < kChainDepth; ++i) {
    EXPECT_EQ(good_data.sorted_transforms[i].handle, transforms[i]);
    EXPECT_EQ(good_data.sorted_transforms[i].child_count, (i == kChainDepth - 1) ? 0u : 1u);
  }

  // Connect all ten nodes together in three cascading diamonds.
  //
  //    0     visited 1 time
  //   / \
  //  1   7   visited 1 time
  //   \ /
  //    2     visited 2 times
  //   / \
  //  3   8   visited 2 times
  //   \ /
  //    4     visited 4 times
  //   / \
  //  5   9   visited 4 times
  //   \ /
  //    6     visited 8 times
  //
  // Total iterations = 1 + 1 + 1 + 2 + 2 + 2 + 4 + 4 + 4 + 8 = 29
  static constexpr uint64_t kDiamondSize = 29u;

  graph.AddChild(transforms[0], transforms[7]);
  graph.AddChild(transforms[7], transforms[2]);
  graph.AddChild(transforms[2], transforms[8]);
  graph.AddChild(transforms[8], transforms[4]);
  graph.AddChild(transforms[4], transforms[9]);
  graph.AddChild(transforms[9], transforms[6]);

  for (uint64_t i = 1; i < kNumTransforms; ++i) {
    graph.ReleaseTransform(transforms[i]);
  }

  good_data = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
  // Since visited nodes are skipped during the working set traversal, the total iterations are
  // exactly the diamond size (kDiamondSize).
  EXPECT_EQ(good_data.iterations, kDiamondSize);
  EXPECT_EQ(good_data.sorted_transforms.size(), kDiamondSize);
  EXPECT_EQ(good_data.dead_transforms.size(), 0u);

  static constexpr std::pair<size_t, uint64_t> kExpectedEntries[] = {
      // Subtree under 0's left child 1
      {0, 2},
      {1, 1},
      {2, 2},
      {3, 1},
      {4, 2},
      {5, 1},
      {6, 0},
      {9, 1},
      {6, 0},
      {8, 1},
      {4, 2},
      {5, 1},
      {6, 0},
      {9, 1},
      {6, 0},
      // Subtree under 0's right child 7
      {7, 1},
      {2, 2},
      {3, 1},
      {4, 2},
      {5, 1},
      {6, 0},
      {9, 1},
      {6, 0},
      {8, 1},
      {4, 2},
      {5, 1},
      {6, 0},
      {9, 1},
      {6, 0},
  };
  static_assert(std::size(kExpectedEntries) == kDiamondSize);

  for (size_t i = 0; i < kDiamondSize; ++i) {
    const auto& [index, child_count] = kExpectedEntries[i];
    EXPECT_EQ(good_data.sorted_transforms[i].handle, transforms[index]) << "at index " << i;
    EXPECT_EQ(good_data.sorted_transforms[i].child_count, child_count) << "at index " << i;
  }
}

TEST(TransformGraphTest, PriorityChildOrdering) {
  TransformGraph graph;

  // Create a normal child edge.
  auto parent = graph.CreateTransform();
  auto normal_child1 = graph.CreateTransform();
  graph.AddChild(parent, normal_child1);

  // Create a priority child edge.
  auto priority_child = graph.CreateTransform();
  graph.SetPriorityChild(parent, priority_child);

  // Create a second normal child edge.
  auto normal_child2 = graph.CreateTransform();
  graph.AddChild(parent, normal_child2);

  // Traverse the graph. The priority edge should come first, and the other two edges should be in
  // creation order.
  auto data = graph.ComputeAndCleanup(parent, kLongIterationLength);
  EXPECT_EQ(data.sorted_transforms.size(), 4u);
  EXPECT_EQ(data.sorted_transforms[0].handle, parent);
  EXPECT_EQ(data.sorted_transforms[1].handle, priority_child);
  EXPECT_EQ(data.sorted_transforms[2].handle, normal_child1);
  EXPECT_EQ(data.sorted_transforms[3].handle, normal_child2);

  // Remove the priority child.
  graph.ClearPriorityChild(parent);

  // Traverse the graph again. The priority child should no longer be present.
  data = graph.ComputeAndCleanup(parent, kLongIterationLength);

  EXPECT_EQ(data.sorted_transforms.size(), 3u);
  EXPECT_EQ(data.sorted_transforms[0].handle, parent);
  EXPECT_EQ(data.sorted_transforms[1].handle, normal_child1);
  EXPECT_EQ(data.sorted_transforms[2].handle, normal_child2);
}

TEST(TransformGraphTest, PriorityChildTrackedSeparately) {
  TransformGraph graph;

  // Create a normal child edge.
  auto parent = graph.CreateTransform();
  auto normal_child = graph.CreateTransform();
  graph.AddChild(parent, normal_child);

  // Create a priority child edge.
  auto priority_child = graph.CreateTransform();
  graph.SetPriorityChild(parent, priority_child);

  // Traverse the graph. The priority edge should come first, and the other two edges should be in
  // creation order.
  auto data = graph.ComputeAndCleanup(parent, kLongIterationLength);
  EXPECT_EQ(data.sorted_transforms.size(), 3u);
  EXPECT_EQ(data.sorted_transforms[0].handle, parent);
  EXPECT_EQ(data.sorted_transforms[1].handle, priority_child);
  EXPECT_EQ(data.sorted_transforms[2].handle, normal_child);

  // Clearing children from the parent shouldn't clear the priority child.
  graph.ClearChildren(parent);

  data = graph.ComputeAndCleanup(parent, kLongIterationLength);
  EXPECT_EQ(data.sorted_transforms.size(), 2u);
  EXPECT_EQ(data.sorted_transforms[0].handle, parent);
  EXPECT_EQ(data.sorted_transforms[1].handle, priority_child);

  // Nor should explicitly calling RemoveChild() on the priority child.
  bool result = graph.RemoveChild(parent, priority_child);
  EXPECT_FALSE(result);

  data = graph.ComputeAndCleanup(parent, kLongIterationLength);
  EXPECT_EQ(data.sorted_transforms.size(), 2u);
  EXPECT_EQ(data.sorted_transforms[0].handle, parent);
  EXPECT_EQ(data.sorted_transforms[1].handle, priority_child);
}

TEST(TransformGraphTest, ReplaceChildren) {
  TransformGraph graph;

  static constexpr uint64_t kNumTransforms = 9;
  auto transforms = CreateTransforms<kNumTransforms>(graph);

  graph.AddChild(transforms[0], transforms[1]);
  graph.AddChild(transforms[0], transforms[2]);

  graph.AddChild(transforms[3], transforms[4]);
  graph.AddChild(transforms[3], transforms[5]);

  std::vector<TransformHandle> new_children = {transforms[6], transforms[7], transforms[8]};
  EXPECT_TRUE(graph.ReplaceChildren(transforms[0], new_children));

  // Calling ReplaceChildren() with non-unique children should return false and transform graph
  // should remain unchanged.
  std::vector<TransformHandle> duplicate_children = {transforms[1], transforms[1]};
  EXPECT_FALSE(graph.ReplaceChildren(transforms[0], duplicate_children));

  // Verify that ReplaceChildren adds new_children to transforms[0] in order.
  auto children_order =
      graph.ComputeAndCleanup(transforms[0], kLongIterationLength).sorted_transforms;
  for (size_t i = 0; i < new_children.size(); i++) {
    // TopologyVector starts with parent
    EXPECT_EQ(children_order[i + 1].handle, new_children[i]);
  }

  // AddChild operations expected to return true when successful and child transform was not
  // already present in parent. We expect true because transforms[1] and transforms[2] should have
  // been removed with the first `ReplaceChildren` operation.
  EXPECT_TRUE(graph.AddChild(transforms[0], transforms[1]));
  EXPECT_TRUE(graph.AddChild(transforms[0], transforms[2]));

  // Expect no change on transforms[3] graph.
  // AddChild operations expected to return false when child transform already present in parent.
  EXPECT_FALSE(graph.AddChild(transforms[3], transforms[4]));
  EXPECT_FALSE(graph.AddChild(transforms[3], transforms[5]));
}

namespace {

TEST(TransformGraphTest, CacheHitReturnsSameTopologyAndUsesOutputResource) {
  class CountingMemoryResource : public std::pmr::memory_resource {
   public:
    explicit CountingMemoryResource(
        std::pmr::memory_resource* upstream = std::pmr::get_default_resource())
        : upstream_(upstream) {}

    size_t allocation_count() const { return allocation_count_; }

   private:
    void* do_allocate(size_t bytes, size_t alignment) override {
      ++allocation_count_;
      return upstream_->allocate(bytes, alignment);
    }

    void do_deallocate(void* p, size_t bytes, size_t alignment) override {
      upstream_->deallocate(p, bytes, alignment);
    }

    bool do_is_equal(const std::pmr::memory_resource& other) const noexcept override {
      return this == &other;
    }

    std::pmr::memory_resource* upstream_;
    size_t allocation_count_ = 0;
  };

  TransformGraph graph;
  auto tree = CreateTree(graph);
  auto released = graph.CreateTransform();
  EXPECT_TRUE(graph.ReleaseTransform(released));
  EXPECT_EQ(graph.slow_path_count_for_test(), 0u);

  // First traversal populates the cache and reports the dead transform.
  CountingMemoryResource miss_resource;
  auto first = graph.ComputeAndCleanup(tree[kTreeRootIndex], kLongIterationLength, &miss_resource);
  EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
  EXPECT_TRUE(IsValidTopologicalSort(tree, first.sorted_transforms));
  EXPECT_EQ(first.iterations, kNumTreeTransforms);
  EXPECT_EQ(first.dead_transforms.size(), 1u);
  EXPECT_TRUE(first.dead_transforms.contains(released));
  EXPECT_TRUE(first.cyclical_edges.empty());
  EXPECT_EQ(first.sorted_transforms.get_allocator().resource(), &miss_resource);
  EXPECT_GT(miss_resource.allocation_count(), 0u);

  // Repeat call without mutations hits the cache, allocates into the new output_resource, and
  // returns empty dead_transforms.
  {
    CountingMemoryResource hit_resource;
    auto second =
        graph.ComputeAndCleanup(tree[kTreeRootIndex], kLongIterationLength, &hit_resource);
    EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
    EXPECT_EQ(second.sorted_transforms, first.sorted_transforms);
    EXPECT_EQ(second.iterations, first.iterations);
    EXPECT_TRUE(second.dead_transforms.empty());
    EXPECT_TRUE(second.cyclical_edges.empty());
    EXPECT_EQ(second.sorted_transforms.get_allocator().resource(), &hit_resource);
    EXPECT_GT(hit_resource.allocation_count(), 0u);
  }

  // Subsequent cache hit after the previous output_resource is destroyed still works with another
  // PMR allocator.
  std::pmr::monotonic_buffer_resource monotonic_resource;
  auto third =
      graph.ComputeAndCleanup(tree[kTreeRootIndex], kLongIterationLength, &monotonic_resource);
  EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
  EXPECT_EQ(third.sorted_transforms, first.sorted_transforms);
  EXPECT_EQ(third.iterations, first.iterations);
  EXPECT_TRUE(third.dead_transforms.empty());
  EXPECT_TRUE(third.cyclical_edges.empty());
  EXPECT_EQ(third.sorted_transforms.get_allocator().resource(), &monotonic_resource);
}

TEST(TransformGraphTest, CacheInvalidatedByAllMutators) {
  TransformGraph graph;
  auto root = graph.CreateTransform();

  // Warm the cache.
  auto data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));
  EXPECT_EQ(data.iterations, 1u);

  // CreateTransform invalidates the cache (iterations reflects the new working-set transform).
  auto t1 = graph.CreateTransform();
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 2u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));
  EXPECT_EQ(data.iterations, 2u);

  // AddChild invalidates the cache.
  EXPECT_TRUE(graph.AddChild(root, t1));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 3u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 1},
                                                           TransformGraph::TopologyEntry{t1, 0}));
  EXPECT_EQ(data.iterations, 2u);

  // Warm the cache with an extra transform before testing SetPriorityChild in isolation.
  auto priority = graph.CreateTransform();
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 4u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 1},
                                                           TransformGraph::TopologyEntry{t1, 0}));
  EXPECT_EQ(data.iterations, 3u);

  // SetPriorityChild invalidates the cache.
  graph.SetPriorityChild(root, priority);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 5u);
  EXPECT_THAT(data.sorted_transforms,
              testing::ElementsAre(TransformGraph::TopologyEntry{root, 2},
                                   TransformGraph::TopologyEntry{priority, 0},
                                   TransformGraph::TopologyEntry{t1, 0}));
  EXPECT_EQ(data.iterations, 3u);

  // ClearPriorityChild invalidates the cache.
  graph.ClearPriorityChild(root);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 6u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 1},
                                                           TransformGraph::TopologyEntry{t1, 0}));
  EXPECT_EQ(data.iterations, 3u);

  // Warm the cache with t2 before testing ReplaceChildren in isolation.
  auto t2 = graph.CreateTransform();
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 7u);
  EXPECT_EQ(data.iterations, 4u);

  // ReplaceChildren (non-empty) invalidates the cache.
  const std::array<TransformHandle, 1> replacement = {t2};
  EXPECT_TRUE(graph.ReplaceChildren(root, replacement));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 8u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 1},
                                                           TransformGraph::TopologyEntry{t2, 0}));
  EXPECT_EQ(data.iterations, 4u);

  // ReplaceChildren (empty) invalidates the cache.
  EXPECT_TRUE(graph.ReplaceChildren(root, {}));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 9u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));
  EXPECT_EQ(data.iterations, 4u);

  // Re-add t2 and warm the cache before testing RemoveChild in isolation.
  EXPECT_TRUE(graph.AddChild(root, t2));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 10u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 1},
                                                           TransformGraph::TopologyEntry{t2, 0}));

  // RemoveChild invalidates the cache.
  EXPECT_TRUE(graph.RemoveChild(root, t2));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 11u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));

  // Add children and warm the cache before testing ClearChildren in isolation.
  EXPECT_TRUE(graph.AddChild(root, t1));
  EXPECT_TRUE(graph.AddChild(root, t2));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 12u);
  EXPECT_EQ(data.sorted_transforms.size(), 3u);

  // ClearChildren invalidates the cache.
  graph.ClearChildren(root);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 13u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));

  // ReleaseTransform invalidates the cache, produces dead_transforms once, and subsequent call
  // hits the cache with empty dead_transforms.
  EXPECT_TRUE(graph.ReleaseTransform(t1));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 14u);
  EXPECT_THAT(data.dead_transforms, testing::UnorderedElementsAre(t1));
  EXPECT_EQ(data.iterations, 3u);

  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 14u);
  EXPECT_TRUE(data.dead_transforms.empty());
  EXPECT_EQ(data.iterations, 3u);

  // ResetGraph invalidates and clears the cache, reporting remaining handles as dead once;
  // slow_path_count_for_test() remains monotonic across ResetGraph.
  graph.ResetGraph(root);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 15u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));
  EXPECT_THAT(data.dead_transforms, testing::UnorderedElementsAre(priority, t2));
  EXPECT_EQ(data.iterations, 1u);

  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 15u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));
  EXPECT_TRUE(data.dead_transforms.empty());
  EXPECT_EQ(data.iterations, 1u);
}

TEST(TransformGraphTest, NoOpMutatorsPreserveCache) {
  TransformGraph graph;
  auto root = graph.CreateTransform();
  auto child = graph.CreateTransform();
  auto priority = graph.CreateTransform();

  // Warm the cache on a root with no normal or priority children.
  auto data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));
  EXPECT_EQ(data.iterations, 3u);

  // No-op ClearChildren, empty ReplaceChildren, and ClearPriorityChild on an empty node hit the
  // cache.
  graph.ClearChildren(root);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));

  EXPECT_TRUE(graph.ReplaceChildren(root, {}));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));

  graph.ClearPriorityChild(root);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));

  EXPECT_FALSE(graph.RemoveChild(root, child));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 1u);

  // Add a normal child and warm the cache.
  EXPECT_TRUE(graph.AddChild(root, child));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 2u);
  EXPECT_THAT(data.sorted_transforms,
              testing::ElementsAre(TransformGraph::TopologyEntry{root, 1},
                                   TransformGraph::TopologyEntry{child, 0}));

  // No-op ClearPriorityChild on a node with normal children (no priority child) hits the cache.
  graph.ClearPriorityChild(root);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 2u);
  EXPECT_THAT(data.sorted_transforms,
              testing::ElementsAre(TransformGraph::TopologyEntry{root, 1},
                                   TransformGraph::TopologyEntry{child, 0}));

  // Duplicate AddChild and missing RemoveChild also preserve the cache.
  EXPECT_FALSE(graph.AddChild(root, child));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 2u);

  EXPECT_FALSE(graph.RemoveChild(root, priority));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 2u);

  // Clear normal children (dirtying once), then verify repeat ClearChildren / empty ReplaceChildren
  // hit the cache.
  graph.ClearChildren(root);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 3u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));

  graph.ClearChildren(root);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 3u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));

  EXPECT_TRUE(graph.ReplaceChildren(root, {}));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 3u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));

  // Set priority child and warm the cache.
  graph.SetPriorityChild(root, priority);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 4u);
  EXPECT_THAT(data.sorted_transforms,
              testing::ElementsAre(TransformGraph::TopologyEntry{root, 1},
                                   TransformGraph::TopologyEntry{priority, 0}));

  // Re-setting the same priority child and calling ClearChildren / empty ReplaceChildren on a node
  // with only a priority child hit the cache.
  graph.SetPriorityChild(root, priority);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 4u);
  EXPECT_THAT(data.sorted_transforms,
              testing::ElementsAre(TransformGraph::TopologyEntry{root, 1},
                                   TransformGraph::TopologyEntry{priority, 0}));

  graph.ClearChildren(root);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 4u);
  EXPECT_THAT(data.sorted_transforms,
              testing::ElementsAre(TransformGraph::TopologyEntry{root, 1},
                                   TransformGraph::TopologyEntry{priority, 0}));

  EXPECT_TRUE(graph.ReplaceChildren(root, {}));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 4u);

  // Re-setting the same priority child when normal children are also present hits the cache.
  EXPECT_TRUE(graph.AddChild(root, child));
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 5u);
  EXPECT_THAT(data.sorted_transforms,
              testing::ElementsAre(TransformGraph::TopologyEntry{root, 2},
                                   TransformGraph::TopologyEntry{priority, 0},
                                   TransformGraph::TopologyEntry{child, 0}));

  graph.SetPriorityChild(root, priority);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 5u);
  EXPECT_THAT(data.sorted_transforms,
              testing::ElementsAre(TransformGraph::TopologyEntry{root, 2},
                                   TransformGraph::TopologyEntry{priority, 0},
                                   TransformGraph::TopologyEntry{child, 0}));

  // Clear normal children while priority child remains, then verify repeat ClearChildren hits the
  // cache.
  graph.ClearChildren(root);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 6u);
  EXPECT_THAT(data.sorted_transforms,
              testing::ElementsAre(TransformGraph::TopologyEntry{root, 1},
                                   TransformGraph::TopologyEntry{priority, 0}));

  graph.ClearChildren(root);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 6u);

  // Clear priority child, then verify repeat ClearPriorityChild hits the cache.
  graph.ClearPriorityChild(root);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 7u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));

  graph.ClearPriorityChild(root);
  data = graph.ComputeAndCleanup(root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 7u);
  EXPECT_THAT(data.sorted_transforms, testing::ElementsAre(TransformGraph::TopologyEntry{root, 0}));
}

TEST(TransformGraphTest, CacheMissOnChangedStartUpdatesCache) {
  TransformGraph graph;
  auto tree1 = CreateTree(graph);
  auto tree2 = CreateTree(graph);
  // Release non-root nodes so each tree has a single working-set entry point and a deterministic
  // iteration count independent of unordered_set bucket order.
  for (uint64_t i = 1; i < kNumTreeTransforms; ++i) {
    EXPECT_TRUE(graph.ReleaseTransform(tree1[i]));
    EXPECT_TRUE(graph.ReleaseTransform(tree2[i]));
  }

  // Populate cache rooted at tree1.
  auto data1 = graph.ComputeAndCleanup(tree1[kTreeRootIndex], kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
  EXPECT_TRUE(IsValidTopologicalSort(tree1, data1.sorted_transforms));
  EXPECT_TRUE(data1.dead_transforms.empty());
  EXPECT_EQ(data1.iterations, 2 * kNumTreeTransforms);

  // Switching start to tree2 must miss the cache and update it to tree2.
  auto data2 = graph.ComputeAndCleanup(tree2[kTreeRootIndex], kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 2u);
  EXPECT_TRUE(IsValidTopologicalSort(tree2, data2.sorted_transforms));
  EXPECT_TRUE(data2.dead_transforms.empty());
  EXPECT_EQ(data2.iterations, 2 * kNumTreeTransforms);

  // Repeat call for tree2 hits the updated cache.
  auto data2_repeat = graph.ComputeAndCleanup(tree2[kTreeRootIndex], kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 2u);
  EXPECT_EQ(data2_repeat.sorted_transforms, data2.sorted_transforms);
  EXPECT_EQ(data2_repeat.iterations, data2.iterations);
  EXPECT_TRUE(data2_repeat.dead_transforms.empty());

  // Switching back to tree1 misses the tree2 cache and recomputes tree1.
  auto data1_again = graph.ComputeAndCleanup(tree1[kTreeRootIndex], kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 3u);
  EXPECT_EQ(data1_again.sorted_transforms, data1.sorted_transforms);
  EXPECT_EQ(data1_again.iterations, data1.iterations);
  EXPECT_TRUE(data1_again.dead_transforms.empty());

  // Repeat call for tree1 hits the updated cache.
  auto data1_repeat = graph.ComputeAndCleanup(tree1[kTreeRootIndex], kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 3u);
  EXPECT_EQ(data1_repeat.sorted_transforms, data1.sorted_transforms);
  EXPECT_EQ(data1_repeat.iterations, data1.iterations);
  EXPECT_TRUE(data1_repeat.dead_transforms.empty());
}

TEST(TransformGraphTest, CacheMissWhenMaxIterationsNotGreaterThanCached) {
  static constexpr uint64_t kChainLength = 5;

  // Case 1: max_iterations == cached_iterations_ must miss cache and invalidate the graph.
  {
    TransformGraph graph;
    auto transforms = CreateTransforms<kChainLength>(graph);
    for (uint64_t i = 0; i < kChainLength - 1; ++i) {
      EXPECT_TRUE(graph.AddChild(transforms[i], transforms[i + 1]));
    }

    auto cached = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
    EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
    EXPECT_EQ(cached.iterations, kChainLength);
    EXPECT_EQ(cached.sorted_transforms.size(), kChainLength);

    // Strictly greater max_iterations hits the cache and keeps the graph valid.
    auto hit = graph.ComputeAndCleanup(transforms[0], kChainLength + 1);
    EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
    EXPECT_EQ(hit.iterations, kChainLength);
    EXPECT_EQ(hit.sorted_transforms, cached.sorted_transforms);

    // Equal max_iterations misses the cache and marks the graph invalid.
    auto equal = graph.ComputeAndCleanup(transforms[0], kChainLength);
    EXPECT_EQ(graph.slow_path_count_for_test(), 2u);
    EXPECT_EQ(equal.iterations, kChainLength);
    EXPECT_EQ(equal.sorted_transforms.size(), kChainLength);
#ifndef NDEBUG
    // NOLINTNEXTLINE(readability-inconsistent-ifelse-braces)
    EXPECT_DEATH(graph.ComputeAndCleanup(transforms[0], kLongIterationLength), "");
#endif

    // ResetGraph restores validity and clears the cache.
    graph.ResetGraph(transforms[0]);
    auto after_reset = graph.ComputeAndCleanup(transforms[0], kChainLength);
    EXPECT_EQ(graph.slow_path_count_for_test(), 3u);
    EXPECT_EQ(after_reset.iterations, 1u);
    EXPECT_EQ(after_reset.sorted_transforms.size(), 1u);
  }

  // Case 2: max_iterations < cached_iterations_ must miss cache, return partial traversal, and
  // mark the graph invalid.
  {
    TransformGraph graph;
    auto transforms = CreateTransforms<kChainLength>(graph);
    for (uint64_t i = 0; i < kChainLength - 1; ++i) {
      EXPECT_TRUE(graph.AddChild(transforms[i], transforms[i + 1]));
    }

    auto cached = graph.ComputeAndCleanup(transforms[0], kLongIterationLength);
    EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
    EXPECT_EQ(cached.iterations, kChainLength);

    static constexpr uint64_t kPartialLimit = 3;
    auto partial = graph.ComputeAndCleanup(transforms[0], kPartialLimit);
    EXPECT_EQ(graph.slow_path_count_for_test(), 2u);
    EXPECT_GE(partial.iterations, kPartialLimit);
    ASSERT_EQ(partial.sorted_transforms.size(), kPartialLimit);
    for (uint64_t i = 0; i < kPartialLimit; ++i) {
      EXPECT_EQ(partial.sorted_transforms[i].handle, transforms[i]);
    }
#ifndef NDEBUG
    // NOLINTNEXTLINE(readability-inconsistent-ifelse-braces)
    EXPECT_DEATH(graph.ComputeAndCleanup(transforms[0], kLongIterationLength), "");
#endif

    graph.ResetGraph(transforms[0]);
    auto after_reset = graph.ComputeAndCleanup(transforms[0], kPartialLimit);
    EXPECT_EQ(graph.slow_path_count_for_test(), 3u);
    EXPECT_EQ(after_reset.iterations, 1u);
    EXPECT_EQ(after_reset.sorted_transforms.size(), 1u);
  }

  // Case 3: Detached transforms make total iterations exceed sorted_transforms.size();
  // max_iterations == total_iterations must still miss cache (even though it exceeds
  // sorted_transforms.size()) and traverse/count the detached transforms.
  {
    static constexpr uint64_t kMainChainLength = 3;
    static constexpr uint64_t kDetachedChainLength = 4;
    static constexpr uint64_t kTotalIterations = kMainChainLength + kDetachedChainLength;

    TransformGraph graph;
    auto main_chain = CreateTransforms<kMainChainLength>(graph);
    for (uint64_t i = 0; i < kMainChainLength - 1; ++i) {
      EXPECT_TRUE(graph.AddChild(main_chain[i], main_chain[i + 1]));
    }
    auto detached_chain = CreateTransforms<kDetachedChainLength>(graph);
    for (uint64_t i = 0; i < kDetachedChainLength - 1; ++i) {
      EXPECT_TRUE(graph.AddChild(detached_chain[i], detached_chain[i + 1]));
    }
    // Release non-root nodes so working_set_ contains only the two chain roots and total
    // iterations is deterministically kMainChainLength + kDetachedChainLength.
    for (uint64_t i = 1; i < kMainChainLength; ++i) {
      EXPECT_TRUE(graph.ReleaseTransform(main_chain[i]));
    }
    for (uint64_t i = 1; i < kDetachedChainLength; ++i) {
      EXPECT_TRUE(graph.ReleaseTransform(detached_chain[i]));
    }

    auto cached = graph.ComputeAndCleanup(main_chain[0], kLongIterationLength);
    EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
    EXPECT_EQ(cached.sorted_transforms.size(), kMainChainLength);
    EXPECT_EQ(cached.iterations, kTotalIterations);
    EXPECT_LT(cached.sorted_transforms.size(), cached.iterations);
    EXPECT_TRUE(cached.dead_transforms.empty());

    // Strictly greater than total iterations hits the cache.
    auto hit = graph.ComputeAndCleanup(main_chain[0], kTotalIterations + 1);
    EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
    EXPECT_EQ(hit.iterations, kTotalIterations);
    EXPECT_EQ(hit.sorted_transforms, cached.sorted_transforms);
    EXPECT_TRUE(hit.dead_transforms.empty());

    // Equal to total iterations (> sorted_transforms.size()) misses the cache, counts the detached
    // transforms, and marks the graph invalid.
    auto equal = graph.ComputeAndCleanup(main_chain[0], kTotalIterations);
    EXPECT_EQ(graph.slow_path_count_for_test(), 2u);
    EXPECT_EQ(equal.sorted_transforms.size(), kMainChainLength);
    EXPECT_EQ(equal.iterations, kTotalIterations);
    EXPECT_TRUE(equal.dead_transforms.empty());
#ifndef NDEBUG
    // NOLINTNEXTLINE(readability-inconsistent-ifelse-braces)
    EXPECT_DEATH(graph.ComputeAndCleanup(main_chain[0], kLongIterationLength), "");
#endif

    // ResetGraph restores validity and reports the detached chain and old main children as dead.
    graph.ResetGraph(main_chain[0]);
    auto after_reset = graph.ComputeAndCleanup(main_chain[0], kTotalIterations);
    EXPECT_EQ(graph.slow_path_count_for_test(), 3u);
    EXPECT_EQ(after_reset.iterations, 1u);
    EXPECT_EQ(after_reset.sorted_transforms.size(), 1u);
    EXPECT_EQ(after_reset.dead_transforms.size(), (kMainChainLength - 1) + kDetachedChainLength);
    for (auto handle : detached_chain) {
      EXPECT_TRUE(after_reset.dead_transforms.contains(handle));
    }
  }
}

TEST(TransformGraphTest, CyclesAreNotCached) {
  TransformGraph graph;
  auto t0 = graph.CreateTransform();
  auto t1 = graph.CreateTransform();
  auto t2 = graph.CreateTransform();
  auto other_root = graph.CreateTransform();

  EXPECT_TRUE(graph.AddChild(t0, t1));
  EXPECT_TRUE(graph.AddChild(t1, t2));
  EXPECT_TRUE(graph.AddChild(t2, t1));

  // First call detects the cycle and must not cache a clean result.
  auto first = graph.ComputeAndCleanup(t0, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 1u);
  ASSERT_EQ(first.cyclical_edges.size(), 1u);
  EXPECT_EQ(first.cyclical_edges.find(t2)->second, t1);

  // Repeat call without mutations still detects the cycle.
  auto second = graph.ComputeAndCleanup(t0, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 2u);
  ASSERT_EQ(second.cyclical_edges.size(), 1u);
  EXPECT_EQ(second.cyclical_edges.find(t2)->second, t1);

  // Calling from an unrelated root also detects the working-set cycle on repeat calls.
  auto other_first = graph.ComputeAndCleanup(other_root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 3u);
  EXPECT_EQ(other_first.cyclical_edges.size(), 1u);

  auto other_second = graph.ComputeAndCleanup(other_root, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 4u);
  EXPECT_EQ(other_second.cyclical_edges.size(), 1u);
  EXPECT_EQ(other_second.cyclical_edges, other_first.cyclical_edges);

  // Once the cycle is broken, subsequent calls are clean and cacheable.
  EXPECT_TRUE(graph.RemoveChild(t2, t1));
  auto clean_first = graph.ComputeAndCleanup(t0, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 5u);
  EXPECT_TRUE(clean_first.cyclical_edges.empty());
  EXPECT_THAT(clean_first.sorted_transforms,
              testing::ElementsAre(TransformGraph::TopologyEntry{t0, 1},
                                   TransformGraph::TopologyEntry{t1, 1},
                                   TransformGraph::TopologyEntry{t2, 0}));

  auto clean_second = graph.ComputeAndCleanup(t0, kLongIterationLength);
  EXPECT_EQ(graph.slow_path_count_for_test(), 5u);
  EXPECT_TRUE(clean_second.cyclical_edges.empty());
  EXPECT_TRUE(clean_second.dead_transforms.empty());
  EXPECT_EQ(clean_second.sorted_transforms, clean_first.sorted_transforms);
  EXPECT_EQ(clean_second.iterations, clean_first.iterations);
}

}  // namespace

}  // namespace test
}  // namespace flatland
