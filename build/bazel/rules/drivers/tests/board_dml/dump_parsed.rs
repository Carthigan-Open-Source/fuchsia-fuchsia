// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use dml_config::dump::run_dump_parsed_cli;
use dml_config::parser::DEFAULT_DML_PARSER_CONFIG;

fn format_custom_metadata(id: &str, data: &[u8], indent: &str) -> Option<String> {
    if id == "raw-test-id" {
        return Some(format!("{indent}custom_len = {}\n", data.len()));
    }
    None
}

fn main() -> anyhow::Result<()> {
    run_dump_parsed_cli(&DEFAULT_DML_PARSER_CONFIG, None, None, None, Some(format_custom_metadata))
}
