# Copyright 2025 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import json
import os
import os.path
import sqlite3
import sys
from collections.abc import Mapping
from typing import Any

# This scripts creates a SQLite database with the following schema (expressed here in DBML):
#
# // Kernel system-level memory statistics.
# Table kernel_stats {
#   name TEXT      // Name of the statistic
#   value INTEGER  // Value of the statistic
# }
#
# // Principals on the system.
# Table principals {
#     // ID of the principal.
#     id INTEGER [PRIMARY KEY]
#     // Human-readable name of the principal.
#     name TEXT
#     // Kind of the principal (e.g. Component or Part)
#     principal_kind TEXT
#     // Type of the principal (e.g. Runnable or Part)
#     principal_type TEXT
#     // Optional: parent (attributor) of the principal.
#     parent INTEGER [ref: > principals.id]
# }
#
# // Names of resources
# Table resource_names {
#     // Identifier of the resource name.
#     id INTEGER [PRIMARY KEY]
#     // Name of the resource
#     name TEXT
# }
#
# // Memory resources
# Table resources {
#     // Kernel object identifier of the resource
#     koid INTEGER [PRIMARY KEY]
#     // ID of the name of this resource
#     name_id INTEGER [ref: > resource_names.id]
#     // Type of this resource (e.g. job, process or vmo)
#     type TEXT
# }
#
# // Virtual Memory Object (a type of resource)
# Table vmos {
#     // Kernel object identifier of the VMO. Has a one-to-(zero or one) link with resources.koid.
#     koid INTEGER [PRIMARY KEY]
#     // Optional: parent of this VMO
#     parent INTEGER [ref: > vmos.koid]
#     // Memory usage of this VMO
#     private_committed_bytes INTEGER
#     private_populated_bytes INTEGER
#     scaled_committed_bytes INTEGER
#     scaled_populated_bytes INTEGER
#     total_committed_bytes INTEGER
#     total_populated_bytes INTEGER
#     // Flags (bitfield) of this VMO
#     flags INTEGER
# }
#
# // Blob annotations for VMOs
# Table blob_annotations {
#     koid INTEGER [ref: > vmos.koid]
#     manifest TEXT // Path to package's manifest
#     path TEXT     // Path of blob in package
# }
#
# // Associative table to join principals and resources.
# Table principals_resources {
#     principal_id INTEGER [primary key, ref: > principals.id]
#     resource_id INTEGER [ref: > resources.koid]
# }
#
# // Attribution claims attaching principals to resources.
# Table claims {
#     resource_id INTEGER [ref: > resources.koid]
#     subject INTEGER [ref: > principals.id]
#     source INTEGER [ref: > principals.id]
#     claim_type TEXT
# }
#
# // VMOs referenced in each process handle table.
# Table process_vmos {
#     process_koid INTEGER [ref: > resources.koid]
#     vmo_koid INTEGER [ref: > resources.koid]
# }
#
# // Parent-child relationships between jobs and child jobs/processes.
# Table job_children {
#     parent_job_koid INTEGER [ref: > resources.koid]
#     child_koid INTEGER [ref: > resources.koid]
#     child_type TEXT
# }
#
# ref: vmos.koid - resources.koid [delete: cascade]


def _create_secondary_indexes(database_connection: sqlite3.Connection) -> None:
    """Creates secondary indexes supporting common attribution and tree queries."""
    index_statements = (
        "CREATE INDEX IF NOT EXISTS idx_principals_resources_principal_id ON principals_resources(principal_id)",
        "CREATE INDEX IF NOT EXISTS idx_principals_resources_resource_id ON principals_resources(resource_id)",
        "CREATE INDEX IF NOT EXISTS idx_vmos_parent ON vmos(parent)",
        "CREATE INDEX IF NOT EXISTS idx_resources_type ON resources(type)",
        "CREATE INDEX IF NOT EXISTS idx_blob_annotations_koid ON blob_annotations(koid)",
        "CREATE INDEX IF NOT EXISTS idx_claims_resource_id ON claims(resource_id)",
        "CREATE INDEX IF NOT EXISTS idx_claims_subject ON claims(subject)",
        "CREATE INDEX IF NOT EXISTS idx_process_vmos_process_koid ON process_vmos(process_koid)",
        "CREATE INDEX IF NOT EXISTS idx_process_vmos_vmo_koid ON process_vmos(vmo_koid)",
        "CREATE INDEX IF NOT EXISTS idx_job_children_parent_job_koid ON job_children(parent_job_koid)",
        "CREATE INDEX IF NOT EXISTS idx_job_children_child_koid ON job_children(child_koid)",
    )
    for index_statement in index_statements:
        database_connection.execute(index_statement)


def _insert_resource_topology(
    database_connection: sqlite3.Connection,
    resource_koid: int,
    resource_type_name: str,
    resource_type_value: Mapping[str, Any],
    data_resource: Mapping[str, Any],
) -> None:
    """Inserts job children, process VMO handle rows, and claims for a resource."""
    if resource_type_name == "Job":
        if (child_jobs := resource_type_value.get("child_jobs")) is not None:
            for child_job_koid in child_jobs:
                database_connection.execute(
                    "INSERT INTO job_children VALUES (?, ?, ?)",
                    (resource_koid, child_job_koid, "Job"),
                )
        if (processes := resource_type_value.get("processes")) is not None:
            for process_koid in processes:
                database_connection.execute(
                    "INSERT INTO job_children VALUES (?, ?, ?)",
                    (resource_koid, process_koid, "Process"),
                )
    elif resource_type_name == "Process":
        if (vmos := resource_type_value.get("vmos")) is not None:
            for vmo_koid in vmos:
                database_connection.execute(
                    "INSERT INTO process_vmos VALUES (?, ?)",
                    (resource_koid, vmo_koid),
                )

    if (claims := data_resource.get("claims")) is not None:
        for claim_entry in claims:
            database_connection.execute(
                "INSERT INTO claims VALUES (?, ?, ?, ?)",
                (
                    resource_koid,
                    claim_entry["subject"],
                    claim_entry["source"],
                    claim_entry["claim_type"],
                ),
            )


def main() -> int:
    parser = argparse.ArgumentParser(
        "components_sql",
        description="This script converts a memory snapshot generated using `ffx --machine json profile memory components --detailed` into a SQLite database",
    )
    parser.add_argument(
        "input",
        help="Input memory profile: detailed machine JSON output of ffx profile memory components. Use '-' for stdin",
    )
    parser.add_argument("output", help="Output file")

    args = parser.parse_args()
    if args.input == "-":
        json_input = json.load(sys.stdin)
    else:
        with open(args.input) as f:
            json_input = json.load(f)
    process_json_input(json_input, args.output)
    return 0


def process_json_input(json_input: Mapping[str, Any], output_path: str) -> None:
    if "Detailed" not in json_input:
        print(
            "Error: The input JSON does not contain a 'Detailed' key. "
            "Please ensure the input is generated using "
            "`ffx --machine json profile memory components --detailed`.",
            file=sys.stderr,
        )
        sys.exit(1)
    else:
        data = json_input["Detailed"]

    if os.path.exists(output_path):
        os.remove(output_path)

    con = sqlite3.connect(output_path)

    con.execute(
        """CREATE TABLE kernel_stats (
        name TEXT PRIMARY KEY,
        value INTEGER
    )"""
    )

    con.executemany(
        """INSERT INTO kernel_stats VALUES (?, ?)""",
        data["kernel"]["memory_statistics"].items(),
    )
    con.executemany(
        """INSERT INTO kernel_stats VALUES (?, ?)""",
        [
            (k, v)
            for k, v in data["kernel"]["compression_statistics"].items()
            if isinstance(v, int)
        ],
    )
    con.executemany(
        """INSERT INTO kernel_stats VALUES (?, ?)""",
        data["performance"].items(),
    )

    con.execute(
        """CREATE TABLE principals (
        id INTEGER PRIMARY KEY,
        name TEXT,
        principal_kind TEXT,
        principal_type TEXT,
        parent INTEGER,
        FOREIGN KEY(parent) REFERENCES principals(id)
    )"""
    )

    con.execute(
        """CREATE TABLE resource_names (
        id INTEGER PRIMARY KEY,
        name TEXT
    )"""
    )

    con.executemany(
        "INSERT INTO resource_names VALUES (?, ?)",
        enumerate(data["resource_names"]),
    )

    con.execute(
        """CREATE TABLE resources (
        koid INTEGER PRIMARY KEY,
        name_id INTEGER,
        type TEXT,
        FOREIGN KEY(name_id) REFERENCES resource_names(id)
    )"""
    )

    con.execute(
        """CREATE TABLE vmos (
        koid INTEGER PRIMARY KEY,
        parent INTEGER,
        private_committed_bytes INTEGER,
        private_populated_bytes INTEGER,
        scaled_committed_bytes INTEGER,
        scaled_populated_bytes INTEGER,
        total_committed_bytes INTEGER,
        total_populated_bytes INTEGER,
        flags INTEGER,
        FOREIGN KEY(parent) REFERENCES resources(koid),
        FOREIGN KEY(koid) REFERENCES resources(koid) ON DELETE CASCADE
    )"""
    )

    con.execute(
        """CREATE TABLE blob_annotations (
        koid INTEGER,
        manifest TEXT,
        path TEXT,
        FOREIGN KEY(koid) REFERENCES vmos(koid) ON DELETE CASCADE
    )"""
    )

    con.execute(
        """CREATE TABLE claims (
        resource_id INTEGER,
        subject INTEGER,
        source INTEGER,
        claim_type TEXT,
        FOREIGN KEY(resource_id) REFERENCES resources(koid),
        FOREIGN KEY(subject) REFERENCES principals(id),
        FOREIGN KEY(source) REFERENCES principals(id)
    )"""
    )

    con.execute(
        """CREATE TABLE process_vmos (
        process_koid INTEGER,
        vmo_koid INTEGER,
        FOREIGN KEY(process_koid) REFERENCES resources(koid),
        FOREIGN KEY(vmo_koid) REFERENCES resources(koid)
    )"""
    )

    con.execute(
        """CREATE TABLE job_children (
        parent_job_koid INTEGER,
        child_koid INTEGER,
        child_type TEXT,
        FOREIGN KEY(parent_job_koid) REFERENCES resources(koid),
        FOREIGN KEY(child_koid) REFERENCES resources(koid)
    )"""
    )

    data_resources = data["resources"]
    for data_resource in data_resources:
        res = data_resource["resource"]
        koid = res["koid"]
        name_id = res["name_index"]
        [(resource_type_name, resource_type_value)] = list(
            res["resource_type"].items()
        )

        con.execute(
            "INSERT INTO resources VALUES (?, ?, ?)",
            (koid, name_id, resource_type_name),
        )

        if resource_type_name == "Vmo":
            vmo = resource_type_value
            con.execute(
                "INSERT INTO vmos VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    koid,
                    vmo["parent"],
                    vmo["private_committed_bytes"],
                    vmo["private_populated_bytes"],
                    vmo["scaled_committed_bytes"],
                    vmo["scaled_populated_bytes"],
                    vmo["total_committed_bytes"],
                    vmo["total_populated_bytes"],
                    vmo["flags"],
                ),
            )

        _insert_resource_topology(
            con,
            koid,
            resource_type_name,
            resource_type_value,
            data_resource,
        )

        for annotation in data_resource["annotations"]:
            if "Blob" in annotation:
                blob = annotation["Blob"]
                con.execute(
                    "INSERT INTO blob_annotations VALUES (?, ?, ?)",
                    (koid, blob["manifest"], blob["path"]),
                )

    con.execute(
        """CREATE TABLE principals_resources (
        principal_id INTEGER,
        resource_id INTEGER,
        FOREIGN KEY(principal_id) REFERENCES principals(id),
        FOREIGN KEY(resource_id) REFERENCES resources(koid)
    )"""
    )

    principals = data["principals"]
    for data_principal in principals:
        principal = data_principal["principal"]
        id = principal["identifier"]
        [(kind, name)] = list(principal["description"].items())

        principal_type = principal["principal_type"]

        con.execute(
            "INSERT INTO principals VALUES (?, ?, ?, ?, ?)",
            (
                id,
                name,
                kind,
                principal_type,
                principal["parent"],
            ),
        )

        for r in data_principal["resources"]:
            con.execute(
                "INSERT INTO principals_resources VALUES (?, ?)", (id, r)
            )

    _create_secondary_indexes(con)
    con.commit()
    con.close()


if __name__ == "__main__":
    main()
