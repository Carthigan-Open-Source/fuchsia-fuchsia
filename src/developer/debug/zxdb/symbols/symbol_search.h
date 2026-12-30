// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_ZXDB_SYMBOLS_SYMBOL_SEARCH_H_
#define SRC_DEVELOPER_DEBUG_ZXDB_SYMBOLS_SYMBOL_SEARCH_H_

#include <cstddef>
#include <cstdint>
#include <optional>
#include <string>
#include <string_view>
#include <vector>

#include "src/developer/debug/zxdb/common/err_or.h"

namespace zxdb {

class ProcessSymbols;

struct SymbolSearchMatch {
  // "::"-joined scope path of the symbol, for example "outer::Widget::Draw".
  std::string name;

  // Number of enclosing scopes (0 for top-level symbols). This supports the console
  // "sym-search --unfold" format, which indents each symbol by its depth.
  size_t depth = 0;

  // Offset in |name| where the last scope component starts ("Draw" in the example above). This
  // supports the console "sym-search --unfold" format, which prints only the last component.
  // Callers can't find it by searching |name| for "::" because index names can contain template
  // arguments such as "vector<std::string>".
  size_t leaf_offset = 0;
};

struct ModuleSymbolSearchResult {
  std::string module_name;
  uint64_t base_address = 0;

  // Matching symbols in index DFS order.
  std::vector<SymbolSearchMatch> matches;
};

struct ProcessSymbolSearchResult {
  std::vector<ModuleSymbolSearchResult> modules;

  // True when at least one more symbol matched after |max_results| matches were collected.
  bool truncated = false;
};

// Searches the symbol indexes of all modules with loaded symbols in |process_symbols|. Modules are
// visited in order of name, then base address, so results are deterministic.
//
// When |pattern| is non-empty, it is compiled as a case-insensitive regular expression and matched
// against the "::"-joined scope path of each symbol. Returns an error if the pattern is invalid.
//
// The search stops after |max_results| matches. Pass std::nullopt to collect all matches.
ErrOr<ProcessSymbolSearchResult> SearchSymbols(const ProcessSymbols& process_symbols,
                                               std::string_view pattern,
                                               std::optional<size_t> max_results);

}  // namespace zxdb

#endif  // SRC_DEVELOPER_DEBUG_ZXDB_SYMBOLS_SYMBOL_SEARCH_H_
