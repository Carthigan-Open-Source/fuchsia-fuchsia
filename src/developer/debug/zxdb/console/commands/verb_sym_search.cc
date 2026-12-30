// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/console/commands/verb_sym_search.h"

#include <optional>
#include <string_view>

#include "src/developer/debug/zxdb/client/process.h"
#include "src/developer/debug/zxdb/client/target.h"
#include "src/developer/debug/zxdb/console/command.h"
#include "src/developer/debug/zxdb/console/console.h"
#include "src/developer/debug/zxdb/console/verbs.h"
#include "src/developer/debug/zxdb/format/output_buffer.h"
#include "src/developer/debug/zxdb/symbols/process_symbols.h"
#include "src/developer/debug/zxdb/symbols/symbol_search.h"
#include "src/lib/fxl/strings/ascii.h"
#include "src/lib/fxl/strings/string_printf.h"

namespace zxdb {

namespace {

constexpr size_t kSymSearchListLimit = 200;

constexpr int kSymSearchUnfold = 1;
constexpr int kSymSearchListAll = 2;

const char kSymSearchShortHelp[] = "sym-search: Search for symbols.";
const char kSymSearchUsage[] = "sym-search [--all] [--unfold] [<regexp>]";
const char kSymSearchHelp[] = R"(
  Searches for symbols loaded by a process.

  By default will display all the symbols loaded by the process, truncated to a
  limit. It is possible to use a regular expression to limit the search to a
  desired symbol(s).

  Default display is nested scoping (namespaces, classes) to be joined by "::".
  While this looks similar to what C++ symbols are, they are not meant to be
  literal C++ symbols, but rather to have a relatively familiar way of
  displaying symbols.

  The symbols are displayed by loaded modules.

Arguments

  <regexp>
      Case insensitive regular expression. Uses the RE2 syntax. This regexp
      will be compared with the full "::"-joined name of every symbol. Any
      successful matches will be included in the output.

      NOTE: Currently using both regexp and unfold (-u) result in the scoping
            symbols to not be outputted. In order to see the complete scopes,
            don't unfold the output.

  --all | -a
      Don't limit the output. By default zxdb will limit the amount of output
      in order not to print thousands of entries.

  --unfold | -u
      This changes to use a "nesting" formatting, in which scoping symbols,
      such as namespaces or classes, indent other symbols.

Examples

  sym-search
      List all the symbols with the default C++-ish nesting collapsing.

      some_module.so

      nested::scoping::symbol
      nested::scoping::other_symbol
      ...

  pr 3 sym-search other
      Filter using "other" as a regular expression for process 3.

      some_module.so

      nested::scoping::other_symbol
      ...

  sym-search --unfold
      List all the symbols in an unfolded fashion.
      This will be truncated.

      some_module.so

      nested
        scoping
          symbol
          other_symbol
      ...
)";

struct CaseInsensitiveCompare {
  bool operator()(const std::string* lhs, const std::string* rhs) const {
    auto lhs_it = lhs->begin();
    auto rhs_it = rhs->begin();

    while (lhs_it != lhs->end() && rhs_it != rhs->end()) {
      char lhs_low = fxl::ToLowerASCII(*lhs_it);
      char rhs_low = fxl::ToLowerASCII(*rhs_it);
      if (lhs_low != rhs_low)
        return lhs_low < rhs_low;

      lhs_it++;
      rhs_it++;
    }

    // The shortest string wins!
    return lhs->size() < rhs->size();
  }
};

void RunVerbSymSearch(const Command& cmd, fxl::RefPtr<CommandContext> cmd_context) {
  if (cmd.args().size() > 1)
    return cmd_context->ReportError(Err("Too many arguments. See \"help sym-search\"."));

  Process* process = cmd.target()->GetProcess();
  if (!process)
    return cmd_context->ReportError(Err("No process is running."));

  std::string_view pattern;
  if (cmd.args().size() == 1) {
    pattern = cmd.args().front();
  }

  ErrOr<ProcessSymbolSearchResult> result = SearchSymbols(
      *process->GetSymbols(), pattern,
      cmd.HasSwitch(kSymSearchListAll) ? std::nullopt : std::optional<size_t>(kSymSearchListLimit));
  if (result.has_error()) {
    cmd_context->ReportError(result.err());
    return;
  }

  const bool unfold = cmd.HasSwitch(kSymSearchUnfold);
  size_t match_count = 0;
  for (const auto& module_result : result.value().modules) {
    cmd_context->Output(OutputBuffer(
        Syntax::kHeading, fxl::StringPrintf("%s\n\n", module_result.module_name.c_str())));

    for (const SymbolSearchMatch& match : module_result.matches) {
      if (unfold) {
        // Indent each symbol by two spaces per enclosing scope and print only its last component.
        int indent = static_cast<int>(2 * match.depth);
        cmd_context->Output(
            fxl::StringPrintf("%*s%s", indent, "", match.name.c_str() + match.leaf_offset));
      } else {
        cmd_context->Output(match.name);
      }
    }
    match_count += module_result.matches.size();
    cmd_context->Output("\n");
  }

  if (result.value().truncated) {
    // Truncation only happens without --all, so the result count equals the default limit.
    cmd_context->Output(fxl::StringPrintf(
        "Limiting results to %zu. Make a more specific filter or use --all.", kSymSearchListLimit));
  } else {
    cmd_context->Output(fxl::StringPrintf("Displaying %zu entries.", match_count));
  }
}

}  // namespace

VerbRecord GetSymSearchVerbRecord() {
  VerbRecord search(&RunVerbSymSearch, {"sym-search"}, kSymSearchShortHelp, kSymSearchUsage,
                    kSymSearchHelp, CommandGroup::kSymbol);
  search.switches.emplace_back(kSymSearchListAll, false, "all", 'a');
  search.switches.emplace_back(kSymSearchUnfold, false, "unfold", 'u');
  return search;
}

}  // namespace zxdb
