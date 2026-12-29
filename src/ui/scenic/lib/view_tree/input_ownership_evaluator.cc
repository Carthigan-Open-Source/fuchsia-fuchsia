// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/view_tree/input_ownership_evaluator.h"

#include <fidl/fuchsia.ui.input.internal/cpp/fidl.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/trace/event.h>
#include <zircon/status.h>

#include <algorithm>
#include <array>
#include <limits>

#include "src/ui/scenic/lib/utils/math.h"

namespace view_tree {

using fuchsia_ui_input_internal::InputOwnershipSignal;

void InputOwnershipEvaluator::SetOwnershipEvent(const zx::event& ownership_event) {
  zx::event dup_event;
  if (ownership_event.is_valid()) {
    zx_status_t status = ownership_event.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup_event);
    if (status != ZX_OK) {
      FX_LOGS(ERROR) << "Failed to duplicate ownership event: " << zx_status_get_string(status);
    }
    FX_DCHECK(status == ZX_OK);
  }
  ownership_event_ = std::move(dup_event);
  last_is_eligible_.reset();
  if (latest_snapshot_) {
    Evaluate();
  }
}

void InputOwnershipEvaluator::RegisterViewRef(zx_koid_t koid) {
  if (koid != ZX_KOID_INVALID) {
    registered_view_koid_ = koid;
    registered_view_seen_ = false;
    if (latest_snapshot_) {
      Evaluate();
    }
  }
}

bool InputOwnershipEvaluator::OnNewViewTreeSnapshot(std::shared_ptr<const Snapshot> snapshot) {
  latest_snapshot_ = std::move(snapshot);
  return Evaluate();
}

bool InputOwnershipEvaluator::Evaluate() {
  TRACE_DURATION("gfx", "InputOwnershipEvaluator::Evaluate");
  if (!latest_snapshot_) {
    return false;
  }
  PruneRegisteredView(*latest_snapshot_);
  const bool is_eligible = IsSingleViewFullscreen(*latest_snapshot_, registered_view_koid_);

  if (ownership_event_.is_valid()) {
    if (!last_is_eligible_.has_value() || *last_is_eligible_ != is_eligible) {
      zx_status_t status = ZX_OK;
      if (is_eligible) {
        status = ownership_event_.signal(
            static_cast<uint32_t>(InputOwnershipSignal::kInputPlatformOwned),
            static_cast<uint32_t>(InputOwnershipSignal::kInputClientOwned));
      } else {
        status = ownership_event_.signal(
            static_cast<uint32_t>(InputOwnershipSignal::kInputClientOwned),
            static_cast<uint32_t>(InputOwnershipSignal::kInputPlatformOwned));
      }
      FX_DCHECK(status == ZX_OK);
      last_is_eligible_ = is_eligible;
    }
  }
  return is_eligible;
}

void InputOwnershipEvaluator::PruneRegisteredView(const Snapshot& snapshot) {
  if (snapshot.root == ZX_KOID_INVALID || snapshot.view_tree.empty()) {
    return;
  }
  if (!registered_view_koid_.has_value()) {
    return;
  }
  const zx_koid_t koid = *registered_view_koid_;
  if (snapshot.view_tree.contains(koid) || snapshot.unconnected_views.contains(koid)) {
    registered_view_seen_ = true;
  } else if (registered_view_seen_) {
    registered_view_koid_.reset();
    registered_view_seen_ = false;
  }
}

bool InputOwnershipEvaluator::IsSingleViewFullscreen(
    const Snapshot& snapshot, std::optional<zx_koid_t> registered_view_koid) {
  TRACE_DURATION("gfx", "InputOwnershipEvaluator::IsSingleViewFullscreen");
  if (!registered_view_koid.has_value()) {
    return false;
  }

  if (snapshot.root == ZX_KOID_INVALID || snapshot.view_tree.empty()) {
    return false;
  }

  auto root_it = snapshot.view_tree.find(snapshot.root);
  if (root_it == snapshot.view_tree.end()) {
    return false;
  }
  const auto& root_node = root_it->second;
  const bool is_forest_root = root_node.is_multi_display_forest_root;

  const zx_koid_t target_koid = *registered_view_koid;
  auto target_it = snapshot.view_tree.find(target_koid);
  if (target_it == snapshot.view_tree.end()) {
    return false;
  }
  const auto* target_node = &target_it->second;

  // Single view check:
  // Target must be a leaf view (no child views).
  if (!target_node->children.empty()) {
    return false;
  }

  const float target_width = target_node->bounding_box.max[0] - target_node->bounding_box.min[0];
  const float target_height = target_node->bounding_box.max[1] - target_node->bounding_box.min[1];
  if (target_width <= 0.f || target_height <= 0.f) {
    return false;
  }

  // If the target view is the root view itself, it must be the sole view in a single-display tree.
  // A synthetic multi-display forest root cannot itself be a client fullscreen view.
  if (target_koid == snapshot.root) {
    if (is_forest_root) {
      return false;
    }
    const float root_width = root_node.bounding_box.max[0] - root_node.bounding_box.min[0];
    const float root_height = root_node.bounding_box.max[1] - root_node.bounding_box.min[1];
    return root_width > 0.f && root_height > 0.f && snapshot.view_tree.size() == 1;
  }

  // Locate the display root governing `target_koid`:
  // - Single-display tree: `snapshot.root` itself.
  // - Multi-display forest: the direct child of `snapshot.root` that is `target_koid` or an
  //   ancestor of `target_koid`.
  zx_koid_t display_root_koid = snapshot.root;
  if (is_forest_root) {
    zx_koid_t walk = target_koid;
    size_t steps = 0;
    while (walk != ZX_KOID_INVALID && steps < snapshot.view_tree.size()) {
      auto it = snapshot.view_tree.find(walk);
      if (it == snapshot.view_tree.end()) {
        return false;
      }
      if (it->second.parent == snapshot.root) {
        display_root_koid = walk;
        break;
      }
      walk = it->second.parent;
      ++steps;
    }
    if (display_root_koid == snapshot.root || !root_node.children.contains(display_root_koid)) {
      return false;
    }
  }

  auto display_root_it = snapshot.view_tree.find(display_root_koid);
  if (display_root_it == snapshot.view_tree.end()) {
    return false;
  }
  const auto& display_root_node = display_root_it->second;
  const float display_root_width =
      display_root_node.bounding_box.max[0] - display_root_node.bounding_box.min[0];
  const float display_root_height =
      display_root_node.bounding_box.max[1] - display_root_node.bounding_box.min[1];
  if (display_root_width <= 0.f || display_root_height <= 0.f) {
    return false;
  }

  // Helper lambda to check if a node's bounding box covers or exceeds display root bounds in
  // display root space.
  auto covers_display_root = [&](zx_koid_t koid, const ViewNode& node) -> bool {
    const auto root_from_node =
        snapshot.GetDestinationViewFromSourceViewTransform(koid, display_root_koid);
    if (!root_from_node.has_value()) {
      return false;
    }

    const std::array<glm::vec2, 4> local_corners = {
        glm::vec2(node.bounding_box.min[0], node.bounding_box.min[1]),
        glm::vec2(node.bounding_box.max[0], node.bounding_box.min[1]),
        glm::vec2(node.bounding_box.min[0], node.bounding_box.max[1]),
        glm::vec2(node.bounding_box.max[0], node.bounding_box.max[1]),
    };

    float root_space_min_x = std::numeric_limits<float>::infinity();
    float root_space_min_y = std::numeric_limits<float>::infinity();
    float root_space_max_x = -std::numeric_limits<float>::infinity();
    float root_space_max_y = -std::numeric_limits<float>::infinity();

    for (const auto& corner : local_corners) {
      const glm::vec2 p = utils::TransformPointerCoords(corner, *root_from_node);
      root_space_min_x = std::min(root_space_min_x, p.x);
      root_space_min_y = std::min(root_space_min_y, p.y);
      root_space_max_x = std::max(root_space_max_x, p.x);
      root_space_max_y = std::max(root_space_max_y, p.y);
    }

    // kEpsilon allows tolerance for floating-point rounding from matrix inversion.
    constexpr float kEpsilon = 1e-3f;
    return (root_space_min_x <= display_root_node.bounding_box.min[0] + kEpsilon &&
            root_space_min_y <= display_root_node.bounding_box.min[1] + kEpsilon &&
            root_space_max_x >= display_root_node.bounding_box.max[0] - kEpsilon &&
            root_space_max_y >= display_root_node.bounding_box.max[1] - kEpsilon);
  };

  size_t accounted_nodes = 1;  // `target_koid`
  if (target_koid != display_root_koid) {
    // Fullscreen check for the target view:
    if (!covers_display_root(target_koid, *target_node)) {
      return false;
    }

    // Verify ancestor chain and intermediate viewport clipping up to `display_root_koid`:
    // Walk parent pointers directly without allocating an ancestor vector. Intermediate ancestors
    // must also cover the display root viewport so the target view is not clipped on display.
    zx_koid_t curr = target_node->parent;
    while (curr != ZX_KOID_INVALID) {
      auto ancestor_it = snapshot.view_tree.find(curr);
      if (ancestor_it == snapshot.view_tree.end()) {
        return false;
      }
      ++accounted_nodes;
      if (accounted_nodes > snapshot.view_tree.size()) {
        return false;
      }
      if (ancestor_it->second.children.size() != 1) {
        return false;
      }
      if (curr == display_root_koid) {
        break;
      }
      if (!covers_display_root(curr, ancestor_it->second)) {
        return false;
      }
      curr = ancestor_it->second.parent;
    }

    if (curr != display_root_koid) {
      return false;
    }
  }

  if (is_forest_root) {
    // Account for the synthetic forest root itself, plus each sibling display's unbranched linear
    // scene chain. Any branching (e.g. a platform overlay or dialog attached on a sibling display)
    // immediately revokes direct client input ownership.
    ++accounted_nodes;
    for (zx_koid_t sibling_root : root_node.children) {
      if (sibling_root == display_root_koid) {
        continue;
      }
      zx_koid_t expected_parent = snapshot.root;
      zx_koid_t curr = sibling_root;
      while (curr != ZX_KOID_INVALID) {
        auto it = snapshot.view_tree.find(curr);
        if (it == snapshot.view_tree.end() || it->second.parent != expected_parent) {
          return false;
        }
        ++accounted_nodes;
        if (accounted_nodes > snapshot.view_tree.size()) {
          return false;
        }
        if (it->second.children.size() > 1) {
          return false;
        }
        if (it->second.children.empty()) {
          break;
        }
        expected_parent = curr;
        curr = *it->second.children.begin();
      }
    }
  }

  // All nodes in the view tree must be accounted for (either the target display's linear fullscreen
  // chain, or in multi-display mode the forest root and unbranched sibling display chains).
  // This guarantees there are no competing/occluding views, sibling views, or overlay views.
  // Note: Only views with ViewRefs in the ViewTree topology are evaluated. Anonymous views
  // or ancestor-level transform content (such as mouse cursor transforms) without separate
  // ViewRef nodes in snapshot.view_tree are intentionally ignored.
  if (snapshot.view_tree.size() != accounted_nodes) {
    return false;
  }

  return true;
}

}  // namespace view_tree
