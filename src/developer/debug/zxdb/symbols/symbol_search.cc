// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/symbols/symbol_search.h"

#include <algorithm>
#include <tuple>
#include <utility>

#include "src/developer/debug/shared/regex.h"
#include "src/developer/debug/zxdb/symbols/index.h"
#include "src/developer/debug/zxdb/symbols/index_node.h"
#include "src/developer/debug/zxdb/symbols/loaded_module_symbols.h"
#include "src/developer/debug/zxdb/symbols/module_symbol_status.h"
#include "src/developer/debug/zxdb/symbols/module_symbols.h"
#include "src/developer/debug/zxdb/symbols/process_symbols.h"

namespace zxdb {

namespace {

struct SearchState {
  const debug::Regex* regex = nullptr;
  std::optional<size_t> max_results;
  size_t total_matches = 0;

  // "::"-joined scope path of the node being visited. Each child appends its name and the caller
  // restores the previous length, so no node needs to join its full path from scratch.
  std::string name;
};

// Visits the children of |node| in DFS order and appends each child whose "::"-joined name matches
// |state.regex| to |matches|. |child_depth| is the number of scopes that enclose the children.
// Returns true when another match is found after |state.max_results| matches were collected.
// NOLINTNEXTLINE(misc-no-recursion)
bool CollectMatchingChildren(const IndexNode& node, size_t child_depth, SearchState& state,
                             std::vector<SymbolSearchMatch>& matches) {
  for (int i = 0; i < std::to_underlying(IndexNode::Kind::kEndPhysical); i++) {
    for (const auto& [child_name, child] : node.MapForKind(static_cast<IndexNode::Kind>(i))) {
      const size_t parent_size = state.name.size();
      if (child_depth > 0) {
        state.name += "::";
      }
      const size_t leaf_offset = state.name.size();
      state.name += child_name;

      bool truncated = false;
      if (!state.regex || state.regex->Match(state.name)) {
        if (state.max_results && state.total_matches >= *state.max_results) {
          truncated = true;
        } else {
          matches.push_back({.name = state.name, .depth = child_depth, .leaf_offset = leaf_offset});
          state.total_matches++;
        }
      }
      if (!truncated) {
        truncated = CollectMatchingChildren(child, child_depth + 1, state, matches);
      }

      // Remove "::<child_name>" so the next sibling appends its name to this node's path.
      state.name.resize(parent_size);
      if (truncated) {
        return true;
      }
    }
  }
  return false;
}

}  // namespace

ErrOr<ProcessSymbolSearchResult> SearchSymbols(const ProcessSymbols& process_symbols,
                                               std::string_view pattern,
                                               std::optional<size_t> max_results) {
  debug::Regex regex;
  if (!pattern.empty()) {
    std::string pattern_str(pattern);
    if (!regex.Init(pattern_str)) {
      return Err("Could not initialize regex %s.", pattern_str.c_str());
    }
  }
  const debug::Regex* regex_ptr = regex.valid() ? &regex : nullptr;

  std::vector<ModuleSymbolStatus> modules = process_symbols.GetStatus();
  std::erase_if(modules, [](const ModuleSymbolStatus& module) {
    return !module.symbols || !module.symbols->module_symbols();
  });
  std::ranges::sort(modules, [](const ModuleSymbolStatus& lhs, const ModuleSymbolStatus& rhs) {
    return std::tie(lhs.name, lhs.base) < std::tie(rhs.name, rhs.base);
  });

  SearchState state{.regex = regex_ptr, .max_results = max_results};
  ProcessSymbolSearchResult result;
  for (const ModuleSymbolStatus& module : modules) {
    ModuleSymbolSearchResult module_result{.module_name = module.name, .base_address = module.base};
    result.truncated = CollectMatchingChildren(module.symbols->module_symbols()->GetIndex().root(),
                                               0, state, module_result.matches);
    if (!module_result.matches.empty()) {
      result.modules.push_back(std::move(module_result));
    }
    if (result.truncated) {
      break;
    }
  }
  return result;
}

}  // namespace zxdb
