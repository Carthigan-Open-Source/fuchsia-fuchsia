# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Estimates maximum stack usage by combining call graph and stack sizes."""

import argparse
import json
import sys
from collections import deque
from pathlib import Path
from typing import Any

import call_graph
from graph import Graph

# Type aliases
SccResults = dict[int, dict[str, Any]]
FunctionInfoByAddr = dict[int, dict[str, Any]]


def _build_condensation_graph(
    cg: Graph,
    sccs: list[list[int]],
) -> tuple[Graph, dict[int, int]]:
    node_to_scc_id = {node: i for i, scc in enumerate(sccs) for node in scc}
    scc_dag = Graph()
    for u in cg.vertices:
        scc_id_u = node_to_scc_id.get(u)
        if scc_id_u is None:
            continue
        scc_dag.add_vertex(scc_id_u)

        if u in cg.graph:
            for v in cg.graph[u]:
                scc_id_v = node_to_scc_id.get(v)
                if scc_id_v is not None and scc_id_u != scc_id_v:
                    scc_dag.add_edge(scc_id_u, scc_id_v)
    return scc_dag, node_to_scc_id


def _compute_local_scc_stack_usage(
    function_info_map: FunctionInfoByAddr,
    sccs: list[list[int]],
    call_frame_overhead: int = 0,
) -> dict[int, int]:
    # Functions with unknown stack usage (None) count as 0, which makes the
    # result a lower bound. _generate_output_json reports them.
    return {
        i: sum(
            (function_info_map.get(func_addr, {}).get("stack_usage") or 0)
            + call_frame_overhead
            for func_addr in scc
        )
        for i, scc in enumerate(sccs)
    }


def _calculate_max_paths(
    scc_dag: Graph, scc_stack_usage: dict[int, int]
) -> tuple[dict[int, int], dict[int, int | None]]:
    max_stack_per_scc: dict[int, int] = {}
    scc_next_hop: dict[int, int | None] = {}

    sorted_sccs = scc_dag.topological_sort()
    for scc_id in reversed(sorted_sccs):
        successors = scc_dag.graph.get(scc_id, [])
        max_downstream_usage = 0
        best_next_scc = None

        if successors:
            best_next_scc = max(
                successors, key=lambda succ: max_stack_per_scc.get(succ, 0)
            )
            max_downstream_usage = max_stack_per_scc.get(best_next_scc, 0)

        max_stack_per_scc[scc_id] = (
            scc_stack_usage.get(scc_id, 0) + max_downstream_usage
        )
        scc_next_hop[scc_id] = best_next_scc

    return max_stack_per_scc, scc_next_hop


def _format_scc_results(
    sccs: list[list[int]],
    function_info_map: FunctionInfoByAddr,
    max_stack_per_scc: dict[int, int],
    scc_next_hop: dict[int, int | None],
) -> SccResults:
    results: SccResults = {}
    for scc_id, scc_nodes in enumerate(sccs):
        functions_in_scc = [
            {
                "name": function_info_map.get(addr, {}).get(
                    "label", f"unknown @ {hex(addr)}"
                ),
                "address": addr,
                "stack_usage": function_info_map.get(addr, {}).get(
                    "stack_usage"
                ),
            }
            for addr in scc_nodes
        ]
        results[scc_id] = {
            "max_stack_usage": max_stack_per_scc.get(scc_id, 0),
            "functions": functions_in_scc,
            "next_scc_on_max_path": scc_next_hop.get(scc_id),
        }
    return results


def calculate_max_stack_usage(
    cg: Graph,
    function_info_map: FunctionInfoByAddr,
    sccs: list[list[int]],
    call_frame_overhead: int = 0,
) -> SccResults:
    """
    Calculates max stack usage and tracks the path for each Strongly Connected Component (SCC).

    Algorithm:
    1. Builds a Condensation Graph (a DAG) by treating each SCC as a single node.
    2. Computes the conservative local stack usage for each SCC by summing up the
       stack sizes of all functions within it, plus call_frame_overhead bytes
       for each function. For a recursive SCC this is only a lower bound.
    3. Performs a bottom-up traversal (reverse topological sort) of the Condensation
       DAG to calculate the maximum cumulative stack usage:
       `MaxStack(SCC) = LocalStack(SCC) + Max(MaxStack(SuccessorSCCs))`
    """
    scc_dag, _ = _build_condensation_graph(cg, sccs)
    scc_local_usage = _compute_local_scc_stack_usage(
        function_info_map, sccs, call_frame_overhead
    )
    max_stack_per_scc, scc_next_hop = _calculate_max_paths(
        scc_dag, scc_local_usage
    )
    return _format_scc_results(
        sccs, function_info_map, max_stack_per_scc, scc_next_hop
    )


def _parse_arguments() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Estimate max stack usage from call graph and stack sizes."
    )
    parser.add_argument(
        "config",
        type=Path,
        nargs="?",
        help="Path to configuration JSON file (optional; without it, the "
        "entry points are the ELF entry point and the dynamic function "
        "symbols)",
    )
    parser.add_argument(
        "callgraph",
        type=Path,
        help="Path to call graph JSON file generated from llvm-readelf",
    )
    return parser.parse_args()


def _load_json_file(path: Path) -> Any:
    """Loads a JSON file from path."""
    try:
        with open(path, "r") as f:
            return json.load(f)
    except ValueError as e:
        raise ValueError(f"{path}: {e}") from e


def _max_stack_path(
    results: SccResults, scc_id: int | None
) -> list[dict[str, Any]]:
    """
    Returns the functions on the path with the maximum stack usage from the
    given SCC, in call order, each with its stack size. All functions of a
    recursive SCC on the path are listed, since all of their stack sizes are
    counted. The condensation graph is acyclic, so the path is finite.
    """
    # TODO(https://fxbug.dev/581031215): Mark the frames that make the
    # estimate a lower bound on the path itself, where a call enters a
    # recursive cycle and where a frame has a dynamically sized object.
    path = []
    while scc_id is not None:
        result = results[scc_id]
        for function in result["functions"]:
            path.append(
                {
                    "address": function["address"],
                    "name": function["name"],
                    "stack": function["stack_usage"],
                }
            )
        scc_id = result["next_scc_on_max_path"]
    return path


def _generate_output_json(
    func_info: FunctionInfoByAddr,
    results: SccResults,
    addr_to_scc_id: dict[int, int],
    adj_list: dict[int, dict[str, Any]],
    entry_functions: list[str | dict[str, Any]],
    cyclic_scc_ids: set[int],
    display_names: dict[int, list[str]],
    unknown_type_targets: list[int],
    call_frame_overhead: int,
) -> dict[str, Any]:
    all_nodes = {}

    for u, info in func_info.items():
        cumulative_stack = 0
        scc_id = addr_to_scc_id.get(u)
        if scc_id is not None and scc_id in results:
            cumulative_stack = results[scc_id]["max_stack_usage"]

        node_data = {
            "name": info.get("label", f"@{hex(u)}"),
            "stack": info.get("stack_usage"),
            "max_cumulative_stack": cumulative_stack,
            "sccId": scc_id,
            "direct": [],
            "indirect": [],
            "uninstrumented": [],
            "unmatched_indirect": [],
            "untyped_indirect": 0,
        }

        adj = adj_list.get(u, {})
        for v in adj.get("direct", []):
            node_data["direct"].append(v)
        for ind_group in adj.get("indirect", []):
            node_data["indirect"].append(ind_group)
        for uninst in adj.get("uninstrumented", []):
            node_data["uninstrumented"].append(uninst)
        for type_id in adj.get("unmatched_indirect", []):
            node_data["unmatched_indirect"].append(type_id)
        node_data["untyped_indirect"] = adj.get("untyped_indirect", 0)

        all_nodes[u] = node_data

    # Recursive SCCs: those with more than one function, or a function that
    # calls itself.
    all_cycles = []
    for scc_id, res in results.items():
        if scc_id in cyclic_scc_ids:
            all_cycles.append(
                {
                    "id": scc_id,
                    "max_stack": res["max_stack_usage"],
                    "nodes": [f["address"] for f in res["functions"]],
                }
            )

    entry_funcs_output: list[dict[str, Any]] = []

    for entry_item in entry_functions:
        if isinstance(entry_item, dict):
            entry_function = entry_item.get("name")
            specified_addr = entry_item.get("address")
        else:
            entry_function = entry_item
            specified_addr = None

        entry_addr: int | None = None
        error = "Entry function not found"
        if specified_addr is not None:
            # An address identifies the function exactly, so it is not
            # second-guessed by looking up the name.
            if specified_addr in addr_to_scc_id:
                entry_addr = specified_addr
        elif isinstance(entry_function, str):
            # Local functions in different translation units can have the
            # same name, so a name can be ambiguous.
            candidates = [
                addr
                for addr, info in func_info.items()
                if entry_function in info.get("names", [])
            ]
            if len(candidates) == 1:
                entry_addr = candidates[0]
            elif candidates:
                error = "Ambiguous entry function name; specify an address"

        if entry_addr is None:
            if entry_function is None and specified_addr in display_names:
                entry_function = display_names[specified_addr][0]
            entry_funcs_output.append(
                {
                    "entry_function": entry_function,
                    "address": specified_addr,
                    "error": error,
                }
            )
            continue

        if entry_function is None:
            entry_function = func_info[entry_addr]["label"]

        entry_scc_id = addr_to_scc_id.get(entry_addr)
        max_stack = 0
        if entry_scc_id is not None and entry_scc_id in results:
            max_stack = results[entry_scc_id]["max_stack_usage"]

        # Find everything reachable from this entry point that makes
        # max_stack only a lower bound.
        reachable = set()
        reachable_cycles: set[int] = set()
        unknown_stack_sizes = []
        uninstrumented_by_addr: dict[int, dict[str, Any]] = {}
        unmatched_indirect_calls = []
        untyped_indirect_calls = []
        has_indirect_calls = False
        queue = deque([entry_addr])
        while queue:
            curr = queue.popleft()
            if curr in reachable:
                continue
            reachable.add(curr)
            if addr_to_scc_id.get(curr) in cyclic_scc_ids:
                reachable_cycles.add(addr_to_scc_id[curr])
            if func_info.get(curr, {}).get("stack_usage") is None:
                unknown_stack_sizes.append(curr)
            curr_adj = adj_list.get(curr, {})
            for uninst_addr in curr_adj.get("uninstrumented", []):
                if uninst_addr not in uninstrumented_by_addr:
                    uninstrumented_by_addr[uninst_addr] = {
                        "address": uninst_addr,
                        "callers": [],
                    }
                    # Names are only for display.
                    if uninst_addr in display_names:
                        uninstrumented_by_addr[uninst_addr][
                            "name"
                        ] = display_names[uninst_addr][0]
                uninstrumented_by_addr[uninst_addr]["callers"].append(curr)
            for type_id in curr_adj.get("unmatched_indirect", []):
                unmatched_indirect_calls.append(
                    {"caller": curr, "type_id": type_id}
                )
            if curr_adj.get("untyped_indirect"):
                untyped_indirect_calls.append(curr)
            if (
                curr_adj.get("indirect")
                or curr_adj.get("unmatched_indirect")
                or curr_adj.get("untyped_indirect")
            ):
                has_indirect_calls = True

            queue.extend(call_graph.callees(curr_adj))

        uninstrumented_list = list(uninstrumented_by_addr.values())
        entry_output: dict[str, Any] = {
            "entry_function": entry_function,
            "address": entry_addr,
            "scc_id": entry_scc_id,
            "max_stack_usage": max_stack,
            "max_stack_path": _max_stack_path(results, entry_scc_id),
            "is_lower_bound": bool(
                reachable_cycles
                or unknown_stack_sizes
                or uninstrumented_list
                or unmatched_indirect_calls
                or untyped_indirect_calls
            ),
            "has_cycles": bool(reachable_cycles),
            "cycles": sorted(reachable_cycles),
            "unknown_stack_sizes": unknown_stack_sizes,
            "uninstrumented_callees": uninstrumented_list,
            "unmatched_indirect_calls": unmatched_indirect_calls,
            "untyped_indirect_calls": untyped_indirect_calls,
        }
        # Functions whose type is unknown could be called by any indirect call.
        if has_indirect_calls and unknown_type_targets:
            entry_output["unknown_type_indirect_targets"] = unknown_type_targets
            entry_output["is_lower_bound"] = True
        entry_funcs_output.append(entry_output)

    return {
        "nodes": all_nodes,
        "cycles": all_cycles,
        "entry_functions": entry_funcs_output,
        "call_frame_overhead": call_frame_overhead,
    }


def estimate(
    config: dict[str, Any] | None, data: call_graph.JsonData
) -> dict[str, Any]:
    """
    Estimates max stack usage and returns the result as a dictionary.

    config is the parsed configuration JSON (or None for defaults), and data
    the file in the parsed output of llvm-readelf --call-graph-info
    --stack-sizes --elf-output-style=JSON for a single linked ELF file, as
    call_graph.single_file() returns it. The call graph section is described
    at https://llvm.org/docs/CallGraphSection.html, and the configuration and
    the output in README.md. Raises ValueError for unsupported input.
    """
    if config is None:
        config = {}
    entry_functions = config.get("entry_functions")
    if entry_functions is None:
        # The entry points that the linked file declares itself: the ELF
        # header entry point, and the functions in its dynamic symbol table.
        addresses = call_graph.get_dynamic_function_symbols(data)
        elf_entry = call_graph.get_elf_entry_point(data)
        if elf_entry is not None:
            addresses.add(elf_entry)
        if not addresses:
            raise ValueError(
                "no entry points: the ELF header entry point is zero or "
                "absent and the dynamic symbol table defines no functions; "
                "configure entry_functions"
            )
        entry_functions = [{"address": addr} for addr in sorted(addresses)]

    stack_sizes = call_graph.parse_stack_sizes(data)
    cg, _, func_info, adj_list = call_graph.build_call_graph(
        data, stack_sizes, config
    )

    call_frame_overhead = config.get("call_frame_overhead")
    if call_frame_overhead is None:
        call_frame_overhead = call_graph.default_call_frame_overhead(data)

    # --- Analysis Logic ---
    addr_to_scc_id = {}

    sccs = cg.get_sccs()
    for i, scc in enumerate(sccs):
        for addr in scc:
            addr_to_scc_id[addr] = i
    cyclic_scc_ids = {i for i, scc in enumerate(sccs) if cg.is_cycle(scc)}

    results = calculate_max_stack_usage(
        cg, func_info, sccs, call_frame_overhead
    )

    excluded = call_graph.get_exclusions(config)
    return _generate_output_json(
        func_info,
        results,
        addr_to_scc_id,
        adj_list,
        entry_functions,
        cyclic_scc_ids,
        call_graph.get_display_names(data),
        call_graph.find_unknown_type_targets(data, excluded),
        call_frame_overhead,
    )


def main() -> int:
    """Main entry point for stack estimator tool."""
    args = _parse_arguments()
    try:
        config = _load_json_file(args.config) if args.config is not None else {}
        data = call_graph.single_file(_load_json_file(args.callgraph))
        output = estimate(config, data)
    except (OSError, ValueError) as e:
        print(f"Error: {e}", file=sys.stderr)
        return 1
    print(json.dumps(output, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
