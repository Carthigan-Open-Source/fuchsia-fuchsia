// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Context;
use serde::Deserialize;
use serde_json::Value;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};

/// Search paths used when resolving `include` entries in DML files.
#[derive(Debug, Default, Clone, Copy)]
pub struct IncludeOptions<'a> {
    pub includeroot: Option<&'a Path>,
    pub includepath: &'a [PathBuf],
}

/// Resolves an `include` entry relative to `including_file`, `--includeroot`,
/// or `--includepath`.
///
/// The returned path is intentionally not canonicalized so Ninja depfiles
/// preserve build-dir-relative paths.
pub fn resolve_include_path(
    include: &str,
    including_file: &Path,
    opts: &IncludeOptions<'_>,
) -> Result<PathBuf, anyhow::Error> {
    if include.is_empty() {
        anyhow::bail!("Empty include path in {}", including_file.display());
    }
    if let Some(rel) = include.strip_prefix("//") {
        if rel.is_empty() || rel.starts_with('/') {
            anyhow::bail!(
                "Invalid '//'-rooted include path '{}' in {}",
                include,
                including_file.display()
            );
        }
        let root = opts.includeroot.ok_or_else(|| {
            anyhow::anyhow!(
                "Include '{}' starts with '//' but --includeroot was not specified",
                include
            )
        })?;
        return Ok(root.join(rel));
    }
    if include.starts_with('/') {
        anyhow::bail!(
            "Absolute include path '{}' is not supported; use a relative path or '//'-rooted path",
            include
        );
    }
    if let Some(parent) = including_file.parent() {
        let relative = parent.join(include);
        if relative.is_file() {
            return Ok(relative);
        }
    }
    for prefix in opts.includepath {
        let candidate = prefix.join(include);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Ok(including_file.parent().map(|p| p.join(include)).unwrap_or_else(|| PathBuf::from(include)))
}

/// Writes a Make/Ninja depfile recording `deps` for `output`, deduplicating
/// repeated entries while preserving deterministic order.
pub fn write_depfile(depfile: &Path, output: &Path, deps: &[PathBuf]) -> Result<(), anyhow::Error> {
    if let Some(parent) = depfile.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).with_context(|| {
            format!("Failed to create parent directory for depfile {}", depfile.display())
        })?;
    }
    let mut seen = HashSet::new();
    let mut contents = format!("{}:", output.display());
    for dep in deps {
        if seen.insert(dep.as_path()) {
            contents.push(' ');
            contents.push_str(&dep.display().to_string());
        }
    }
    contents.push('\n');
    std::fs::write(depfile, contents)
        .with_context(|| format!("Failed to write depfile {}", depfile.display()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConstantsShard {
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    constants: serde_json::Map<String, Value>,
}

/// Table of named compile-time constants merged from included `.dml` constant
/// shards and inline `constants` blocks across DML manifests and shards.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ConstantTable {
    entries: HashMap<String, Value>,
    namespaces: HashSet<String>,
}

fn is_valid_segment(segment: &str) -> bool {
    let mut chars = segment.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {
            chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        }
        _ => false,
    }
}

impl ConstantTable {
    /// Loads an included `.dml` constants shard (and any transitively included
    /// `.dml` constant shards) and merges its entries into this table.
    ///
    /// Canonical paths are used only for cycle detection and diamond
    /// deduplication; non-canonicalized paths are pushed into `included_deps`
    /// for Ninja depfile generation.
    pub fn load_dml_include(
        &mut self,
        path: &Path,
        opts: &IncludeOptions<'_>,
        visiting: &mut HashSet<PathBuf>,
        processed: &mut HashSet<PathBuf>,
        included_deps: &mut Vec<PathBuf>,
    ) -> Result<(), anyhow::Error> {
        self.load_dml_shard(path, opts, visiting, processed, included_deps, false)
    }

    /// Loads a root `.dml` constants file and any transitively included `.dml`
    /// constant shards without recording `path` itself in `included_deps`
    /// (matching Ninja depfile conventions where the primary input is already
    /// declared by the build rule).
    pub fn load_dml_root(
        &mut self,
        path: &Path,
        opts: &IncludeOptions<'_>,
        visiting: &mut HashSet<PathBuf>,
        processed: &mut HashSet<PathBuf>,
        included_deps: &mut Vec<PathBuf>,
    ) -> Result<(), anyhow::Error> {
        self.load_dml_shard(path, opts, visiting, processed, included_deps, true)
    }

    fn load_dml_shard(
        &mut self,
        path: &Path,
        opts: &IncludeOptions<'_>,
        visiting: &mut HashSet<PathBuf>,
        processed: &mut HashSet<PathBuf>,
        included_deps: &mut Vec<PathBuf>,
        is_root: bool,
    ) -> Result<(), anyhow::Error> {
        let canonical = path.canonicalize().with_context(|| {
            if is_root {
                format!("Failed to resolve constants file {}", path.display())
            } else {
                format!("Failed to resolve included DML file {}", path.display())
            }
        })?;
        if visiting.contains(&canonical) {
            anyhow::bail!("Circular include detected: {}", canonical.display());
        }
        if processed.contains(&canonical) {
            return Ok(());
        }

        visiting.insert(canonical.clone());
        if !is_root {
            included_deps.push(path.to_path_buf());
        }

        let file = File::open(path)
            .with_context(|| format!("Failed to open constants file {}", path.display()))?;
        let shard: ConstantsShard = serde_json5::from_reader(file)
            .with_context(|| format!("Failed to parse constants file {}", path.display()))?;

        for inc in &shard.include {
            if !inc.ends_with(".dml") {
                let kind = if is_root { "Constants file" } else { "Included constants file" };
                anyhow::bail!("{kind} {} cannot include non-DML file '{}'", path.display(), inc);
            }
            let resolved = resolve_include_path(inc, path, opts)?;
            self.load_dml_shard(&resolved, opts, visiting, processed, included_deps, false)?;
        }

        self.merge_map(&shard.constants, &path.display().to_string())?;

        visiting.remove(&canonical);
        processed.insert(canonical);
        Ok(())
    }

    /// Validates that `val` is a JSON object and merges its constant entries
    /// into this table.
    pub fn merge_value(&mut self, val: &Value, source: &str) -> Result<(), anyhow::Error> {
        let Value::Object(map) = val else {
            anyhow::bail!("'constants' in {source} must be an object");
        };
        self.merge_map(map, source)
    }

    /// Recursively flattens `map` (joining nested namespace keys with `.`),
    /// validates key segments and leaf values, and merges entries into this
    /// table.
    pub fn merge_map(
        &mut self,
        map: &serde_json::Map<String, Value>,
        source: &str,
    ) -> Result<(), anyhow::Error> {
        self.merge_map_with_prefix(map, None, source)
    }

    fn merge_map_with_prefix(
        &mut self,
        map: &serde_json::Map<String, Value>,
        prefix: Option<&str>,
        source: &str,
    ) -> Result<(), anyhow::Error> {
        for (segment, val) in map {
            if !is_valid_segment(segment) {
                anyhow::bail!(
                    "Invalid constant key segment '{segment}' in {source}: must start with an ASCII letter or '_' and contain only ASCII alphanumeric characters or '_'"
                );
            }
            let full_key = match prefix {
                Some(parent) => format!("{parent}.{segment}"),
                None => segment.clone(),
            };
            match val {
                Value::Object(nested) => {
                    if nested.is_empty() {
                        anyhow::bail!("Empty constant namespace '{full_key}' in {source}");
                    }
                    if self.entries.contains_key(&full_key) {
                        anyhow::bail!(
                            "Conflicting definition for constant '{full_key}': already defined as a scalar value, cannot redefine as a namespace in {source}"
                        );
                    }
                    self.merge_map_with_prefix(nested, Some(&full_key), source)?;
                    self.namespaces.insert(full_key);
                }
                Value::Number(number) => {
                    if !number.is_i64() && !number.is_u64() {
                        anyhow::bail!(
                            "Floating-point constant '{full_key}' ({number}) in {source} is not supported; only integer, string, or boolean constants are allowed"
                        );
                    }
                    self.insert_entry(full_key, val, source)?;
                }
                Value::Bool(_) | Value::String(_) => {
                    self.insert_entry(full_key, val, source)?;
                }
                Value::Null | Value::Array(_) => {
                    anyhow::bail!(
                        "Unsupported constant value for '{full_key}' in {source}: only integer, string, or boolean constants are allowed"
                    );
                }
            }
        }
        Ok(())
    }

    fn insert_entry(
        &mut self,
        full_key: String,
        val: &Value,
        source: &str,
    ) -> Result<(), anyhow::Error> {
        if self.namespaces.contains(&full_key) {
            anyhow::bail!(
                "Conflicting definition for constant '{full_key}': already defined as a namespace, cannot redefine as a scalar value in {source}"
            );
        }
        match self.entries.entry(full_key) {
            Entry::Occupied(occupied) => {
                if occupied.get() != val {
                    anyhow::bail!(
                        "Conflicting constant '{}': existing value {}, new value {} in {source}",
                        occupied.key(),
                        occupied.get(),
                        val
                    );
                }
            }
            Entry::Vacant(vacant) => {
                vacant.insert(val.clone());
            }
        }
        Ok(())
    }

    /// Recursively resolves unprefixed constant references (`"name"`,
    /// `"ns.name"`) in place.
    ///
    /// Resolution is single-pass: a string constant whose value happens to
    /// match another constant name is not re-resolved. If a string contains
    /// `.` and does not match a leaf constant, it is checked against known
    /// constant namespaces (excluding bare `"fuchsia"`) to catch typos and
    /// accidental namespace references.
    ///
    /// Object entries keyed by `"schema"` are skipped.
    pub fn resolve_value(&self, val: &mut Value) -> Result<(), anyhow::Error> {
        let replacement = match val {
            Value::String(text) => {
                if let Some(resolved) = self.entries.get(text.as_str()) {
                    Some(resolved.clone())
                } else if text.contains('.') {
                    if self.namespaces.contains(text.as_str()) {
                        anyhow::bail!("'{text}' is a constant namespace, not a scalar constant");
                    }
                    for (dot_index, _) in text.rmatch_indices('.') {
                        let prefix = &text[..dot_index];
                        if prefix != "fuchsia" && self.namespaces.contains(prefix) {
                            anyhow::bail!(
                                "Undefined constant '{text}' in constant namespace '{prefix}'"
                            );
                        }
                    }
                    None
                } else {
                    None
                }
            }
            Value::Array(items) => {
                for item in items.iter_mut() {
                    self.resolve_value(item)?;
                }
                None
            }
            Value::Object(map) => {
                for (key, value) in map.iter_mut() {
                    if key == "schema" {
                        continue;
                    }
                    self.resolve_value(value)?;
                }
                None
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => None,
        };
        if let Some(resolved) = replacement {
            *val = resolved;
        }
        Ok(())
    }

    /// Resolves constant references in the data and bind sections of a board
    /// DML manifest (or included board shard), leaving structural identifiers
    /// (component names, URLs, binary paths, service names, include paths, and
    /// schemas) untouched.
    pub fn resolve_board_dml(&self, root: &mut Value) -> Result<(), anyhow::Error> {
        let Some(obj) = root.as_object_mut() else {
            return Ok(());
        };
        if let Some(program) = obj.get_mut("program") {
            self.resolve_program(program)?;
        }
        for offer_key in ["offer", "offers"] {
            if let Some(offers) = obj.get_mut(offer_key).and_then(Value::as_array_mut) {
                for offer in offers.iter_mut() {
                    if let Some(offer_map) = offer.as_object_mut() {
                        for (key, value) in offer_map.iter_mut() {
                            match key.as_str() {
                                "name" | "from" | "to" | "service" | "driver_config" => continue,
                                "metadata" => {
                                    if let Some(meta_map) = value.as_object_mut() {
                                        for (meta_key, meta_val) in meta_map.iter_mut() {
                                            if matches!(meta_key.as_str(), "id" | "schema") {
                                                continue;
                                            }
                                            self.resolve_value(meta_val)?;
                                        }
                                    }
                                }
                                _ => self.resolve_value(value)?,
                            }
                        }
                    }
                }
            }
        }
        if let Some(children) = obj.get_mut("children").and_then(Value::as_array_mut) {
            for child in children.iter_mut() {
                if let Some(child_map) = child.as_object_mut() {
                    for (key, value) in child_map.iter_mut() {
                        match key.as_str() {
                            "name" | "url" => continue,
                            "metadata" => {
                                if let Some(meta_items) = value.as_array_mut() {
                                    for meta_item in meta_items.iter_mut() {
                                        if let Some(meta_map) = meta_item.as_object_mut() {
                                            for (meta_key, meta_val) in meta_map.iter_mut() {
                                                if meta_key == "id" {
                                                    continue;
                                                }
                                                self.resolve_value(meta_val)?;
                                            }
                                        }
                                    }
                                }
                            }
                            _ => self.resolve_value(value)?,
                        }
                    }
                }
            }
        }
        if let Some(iommus) = obj.get_mut("iommus").and_then(Value::as_array_mut) {
            for iommu in iommus.iter_mut() {
                if let Some(iommu_map) = iommu.as_object_mut() {
                    for (key, value) in iommu_map.iter_mut() {
                        if key == "name" {
                            continue;
                        }
                        self.resolve_value(value)?;
                    }
                }
            }
        }
        if let Some(use_val) = obj.get_mut("use") {
            self.resolve_use_entries(use_val)?;
        }
        Ok(())
    }

    /// Resolves constant references in the bind and constraint sections of a
    /// driver DML manifest, leaving structural identifiers (component names,
    /// binary paths, service names, include paths, schemas, and config)
    /// untouched.
    pub fn resolve_driver_dml(&self, root: &mut Value) -> Result<(), anyhow::Error> {
        let Some(obj) = root.as_object_mut() else {
            return Ok(());
        };
        if let Some(program) = obj.get_mut("program") {
            self.resolve_program(program)?;
        }
        if let Some(use_val) = obj.get_mut("use") {
            self.resolve_use_entries(use_val)?;
        }
        Ok(())
    }

    fn resolve_program(&self, program: &mut Value) -> Result<(), anyhow::Error> {
        let Some(program_map) = program.as_object_mut() else {
            return Ok(());
        };
        for key in ["bind", "requirements"] {
            if let Some(bind_val) = program_map.get_mut(key) {
                self.resolve_bind_value(bind_val)?;
            }
        }
        Ok(())
    }

    fn resolve_use_entries(&self, use_val: &mut Value) -> Result<(), anyhow::Error> {
        let Some(entries) = use_val.as_array_mut() else {
            return Ok(());
        };
        for entry in entries.iter_mut() {
            let Some(entry_map) = entry.as_object_mut() else {
                continue;
            };
            for key in ["bind", "requirements"] {
                if let Some(bind_val) = entry_map.get_mut(key) {
                    self.resolve_bind_value(bind_val)?;
                }
            }
            if let Some(constraints_val) = entry_map.get_mut("constraints") {
                self.resolve_value(constraints_val)?;
            }
        }
        Ok(())
    }

    fn resolve_bind_value(&self, val: &mut Value) -> Result<(), anyhow::Error> {
        let Some(map) = val.as_object_mut() else {
            return Ok(());
        };
        for (key, value) in map.iter_mut() {
            match key.as_str() {
                "primary" => {
                    if let Some(primary_map) = value.as_object_mut() {
                        for (primary_key, primary_value) in primary_map.iter_mut() {
                            match primary_key.as_str() {
                                "node" => continue,
                                "one_of" => {
                                    if let Some(alternatives) = primary_value.as_array_mut() {
                                        for alternative in alternatives.iter_mut() {
                                            self.resolve_bind_value(alternative)?;
                                        }
                                    }
                                }
                                _ => self.resolve_value(primary_value)?,
                            }
                        }
                    }
                }
                "one_of" => {
                    if let Some(alternatives) = value.as_array_mut() {
                        for alternative in alternatives.iter_mut() {
                            self.resolve_bind_value(alternative)?;
                        }
                    }
                }
                "composite_name" | "name" => continue,
                _ => self.resolve_value(value)?,
            }
        }
        Ok(())
    }

    /// Renders this constant table as a C++ header file.
    pub fn generate_cpp_constants(
        &self,
        namespace: &str,
        include_guard: &str,
        year: &str,
    ) -> Result<String, anyhow::Error> {
        validate_cpp_include_guard(include_guard)?;
        let outer_namespaces = parse_cpp_namespaces(namespace)?;
        let tree = build_constant_tree(&self.entries)?;

        let has_int = self.entries.values().any(|v| v.is_number());
        let has_string = self.entries.values().any(|v| v.is_string());

        let mut out = String::new();
        out.push_str(&format!(
            "// Copyright {year} The Fuchsia Authors. All rights reserved.\n\
             // Use of this source code is governed by a BSD-style license that can be\n\
             // found in the LICENSE file.\n\
             \n\
             // WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.\n\
             \n\
             #ifndef {include_guard}\n\
             #define {include_guard}\n"
        ));

        if has_int || has_string {
            out.push('\n');
            if has_int {
                out.push_str("#include <cstdint>\n");
            }
            if has_string {
                out.push_str("#include <string_view>\n");
            }
        }

        if !outer_namespaces.is_empty() {
            out.push('\n');
            for ns in &outer_namespaces {
                out.push_str(&format!("namespace {ns} {{\n"));
            }
        }

        if !tree.is_empty() {
            out.push('\n');
            emit_cpp_nodes(&mut out, &tree)?;
            out.push('\n');
        } else if !outer_namespaces.is_empty() {
            out.push('\n');
        }

        for ns in outer_namespaces.iter().rev() {
            out.push_str(&format!("}}  // namespace {ns}\n"));
        }

        if !outer_namespaces.is_empty() || tree.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("#endif  // {include_guard}\n"));
        Ok(out)
    }

    /// Renders this constant table as a Rust source file.
    pub fn generate_rust_constants(&self, year: &str) -> Result<String, anyhow::Error> {
        let tree = build_constant_tree(&self.entries)?;

        let mut out = String::new();
        out.push_str(&format!(
            "// Copyright {year} The Fuchsia Authors. All rights reserved.\n\
             // Use of this source code is governed by a BSD-style license that can be\n\
             // found in the LICENSE file.\n\
             \n\
             // WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.\n\
             \n\
             #![allow(dead_code, non_snake_case, non_upper_case_globals)]\n"
        ));

        if !tree.is_empty() {
            out.push('\n');
            emit_rust_nodes(&mut out, &tree, 0)?;
        }

        Ok(out)
    }
}

enum ConstantNode<'a> {
    Leaf(&'a Value),
    Namespace(BTreeMap<String, ConstantNode<'a>>),
}

fn build_constant_tree<'a>(
    entries: &'a HashMap<String, Value>,
) -> Result<BTreeMap<String, ConstantNode<'a>>, anyhow::Error> {
    let mut root: BTreeMap<String, ConstantNode<'a>> = BTreeMap::new();
    for (full_key, value) in entries {
        let mut current = &mut root;
        let mut segments = full_key.split('.').peekable();
        while let Some(seg) = segments.next() {
            if segments.peek().is_none() {
                if current.insert(seg.to_string(), ConstantNode::Leaf(value)).is_some() {
                    anyhow::bail!("Conflicting constant node for '{full_key}'");
                }
            } else {
                let node = current
                    .entry(seg.to_string())
                    .or_insert_with(|| ConstantNode::Namespace(BTreeMap::new()));
                match node {
                    ConstantNode::Namespace(children) => current = children,
                    ConstantNode::Leaf(_) => {
                        anyhow::bail!("Conflicting constant namespace for '{full_key}'");
                    }
                }
            }
        }
    }
    Ok(root)
}

fn is_cpp_keyword(s: &str) -> bool {
    matches!(
        s,
        "alignas"
            | "alignof"
            | "and"
            | "and_eq"
            | "asm"
            | "auto"
            | "bitand"
            | "bitor"
            | "bool"
            | "break"
            | "case"
            | "catch"
            | "char"
            | "char8_t"
            | "char16_t"
            | "char32_t"
            | "class"
            | "compl"
            | "concept"
            | "const"
            | "consteval"
            | "constexpr"
            | "constinit"
            | "const_cast"
            | "continue"
            | "co_await"
            | "co_return"
            | "co_yield"
            | "decltype"
            | "default"
            | "delete"
            | "do"
            | "double"
            | "dynamic_cast"
            | "else"
            | "enum"
            | "explicit"
            | "export"
            | "extern"
            | "false"
            | "float"
            | "for"
            | "friend"
            | "goto"
            | "if"
            | "inline"
            | "int"
            | "long"
            | "mutable"
            | "namespace"
            | "new"
            | "noexcept"
            | "not"
            | "not_eq"
            | "nullptr"
            | "operator"
            | "or"
            | "or_eq"
            | "private"
            | "protected"
            | "public"
            | "register"
            | "reinterpret_cast"
            | "requires"
            | "return"
            | "short"
            | "signed"
            | "sizeof"
            | "static"
            | "static_assert"
            | "static_cast"
            | "struct"
            | "switch"
            | "template"
            | "this"
            | "thread_local"
            | "throw"
            | "true"
            | "try"
            | "typedef"
            | "typeid"
            | "typename"
            | "union"
            | "unsigned"
            | "using"
            | "virtual"
            | "void"
            | "volatile"
            | "wchar_t"
            | "while"
            | "xor"
            | "xor_eq"
    )
}

fn is_rust_keyword(s: &str) -> bool {
    matches!(
        s,
        // Rust edition 2024 strict keywords.
        "as"
            | "async"
            | "await"
            | "break"
            | "const"
            | "continue"
            | "crate"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "gen"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "ref"
            | "return"
            | "self"
            | "Self"
            | "static"
            | "struct"
            | "super"
            | "trait"
            | "true"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            // Rust edition 2024 reserved keywords.
            | "abstract"
            | "become"
            | "box"
            | "do"
            | "final"
            | "macro"
            | "override"
            | "priv"
            | "try"
            | "typeof"
            | "unsized"
            | "virtual"
            | "yield"
    )
}

fn validate_cpp_constant_ident(ident: &str, kind: &str) -> Result<(), anyhow::Error> {
    if !is_valid_segment(ident) {
        anyhow::bail!("Invalid C++ {kind} identifier '{ident}'");
    }
    if ident == "_" || is_cpp_keyword(ident) {
        anyhow::bail!(
            "Invalid C++ {kind} identifier '{ident}': C++ keywords and '_' cannot be used in generated C++ code"
        );
    }
    Ok(())
}

fn validate_rust_constant_ident(ident: &str, kind: &str) -> Result<(), anyhow::Error> {
    if !is_valid_segment(ident) {
        anyhow::bail!("Invalid Rust {kind} identifier '{ident}'");
    }
    if ident == "_" || is_rust_keyword(ident) {
        anyhow::bail!(
            "Invalid Rust {kind} identifier '{ident}': Rust 2024 keywords and '_' cannot be used in generated Rust code"
        );
    }
    Ok(())
}

fn validate_header_path(path: &str) -> Result<(), anyhow::Error> {
    if path.is_empty() {
        anyhow::bail!("Invalid --header-path '': must not be empty");
    }
    if path.starts_with('/') || path.ends_with('/') || path.contains("//") {
        anyhow::bail!(
            "Invalid --header-path '{path}': must be a clean relative path without leading/trailing '/' or '//'"
        );
    }
    if path.contains('\\') {
        anyhow::bail!("Invalid --header-path '{path}': must not contain backslashes");
    }
    if path.split('/').any(|seg| seg == "." || seg == "..") {
        anyhow::bail!("Invalid --header-path '{path}': must not contain '.' or '..' path segments");
    }
    Ok(())
}

fn validate_cpp_include_guard(guard: &str) -> Result<(), anyhow::Error> {
    if !is_valid_segment(guard) || guard == "_" {
        anyhow::bail!(
            "Invalid C++ include guard '{guard}': must start with an ASCII letter or '_' (not sole '_') and contain only ASCII alphanumeric characters or '_'"
        );
    }
    if guard.contains("__") {
        anyhow::bail!("Invalid C++ include guard '{guard}': must not contain reserved '__'");
    }
    if guard
        .strip_prefix('_')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_uppercase()))
    {
        anyhow::bail!(
            "Invalid C++ include guard '{guard}': must not start with '_' followed by an uppercase letter"
        );
    }
    Ok(())
}

fn derive_include_guard(path: &str) -> Result<String, anyhow::Error> {
    let mut guard = String::with_capacity(path.len() + 5);
    let mut prev_was_underscore = false;
    let mut has_alnum = false;
    for ch in path.chars() {
        if ch.is_ascii_alphanumeric() {
            guard.push(ch.to_ascii_uppercase());
            prev_was_underscore = false;
            has_alnum = true;
        } else if has_alnum && !prev_was_underscore {
            guard.push('_');
            prev_was_underscore = true;
        }
    }
    if !has_alnum {
        anyhow::bail!(
            "Cannot derive C++ include guard from '{path}': path must contain at least one ASCII alphanumeric character"
        );
    }
    if guard.starts_with(|c: char| c.is_ascii_digit()) {
        guard.insert_str(0, "DML_");
    }
    if !guard.ends_with('_') {
        guard.push('_');
    }
    Ok(guard)
}

fn parse_cpp_namespaces(namespace: &str) -> Result<Vec<&str>, anyhow::Error> {
    if namespace.is_empty() {
        return Ok(Vec::new());
    }
    let segments: Vec<&str> = namespace.split("::").collect();
    for seg in &segments {
        if !is_valid_segment(seg) {
            anyhow::bail!(
                "Invalid C++ namespace segment '{seg}' in '{namespace}': must start with an ASCII letter or '_' and contain only ASCII alphanumeric characters or '_'"
            );
        }
        if *seg == "_" || is_cpp_keyword(seg) {
            anyhow::bail!(
                "Invalid C++ namespace segment '{seg}' in '{namespace}': C++ keywords and '_' cannot be used as namespace identifiers"
            );
        }
    }
    Ok(segments)
}

fn format_unsigned(u: u64) -> String {
    if u < 10 { format!("{u}") } else { format!("0x{u:x}") }
}

fn escape_cpp_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let mut utf8_buf = [0u8; 4];
    let mut prev_was_question = false;
    for ch in s.chars() {
        match ch {
            '?' if prev_was_question => {
                // Keep prev_was_question = true because the last emitted char in
                // `out` is still '?' (C++ phase-1 trigraph scanning runs before
                // escape processing, so "???=" must become "?\?\?=").
                out.push_str("\\?");
                continue;
            }
            '?' => {
                out.push('?');
                prev_was_question = true;
                continue;
            }
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_ascii_control() => {
                out.push_str(&format!("\\{:03o}", c as u8));
            }
            c if c.is_control() => {
                for b in c.encode_utf8(&mut utf8_buf).as_bytes() {
                    out.push_str(&format!("\\{:03o}", b));
                }
            }
            c => out.push(c),
        }
        prev_was_question = false;
    }
    out.push('"');
    out
}

fn emit_cpp_nodes(
    out: &mut String,
    nodes: &BTreeMap<String, ConstantNode<'_>>,
) -> Result<(), anyhow::Error> {
    let mut prev_was_namespace = false;
    for (idx, (key, node)) in nodes.iter().enumerate() {
        match node {
            ConstantNode::Leaf(value) => {
                validate_cpp_constant_ident(key, "constant")?;
                if prev_was_namespace {
                    out.push('\n');
                }
                emit_cpp_leaf(out, key, value)?;
                prev_was_namespace = false;
            }
            ConstantNode::Namespace(children) => {
                validate_cpp_constant_ident(key, "namespace")?;
                if idx > 0 {
                    out.push('\n');
                }
                out.push_str(&format!("namespace {key} {{\n\n"));
                emit_cpp_nodes(out, children)?;
                out.push_str(&format!("\n}}  // namespace {key}\n"));
                prev_was_namespace = true;
            }
        }
    }
    Ok(())
}

fn emit_cpp_leaf(out: &mut String, key: &str, value: &Value) -> Result<(), anyhow::Error> {
    match value {
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                if u <= u32::MAX as u64 {
                    out.push_str(&format!(
                        "inline constexpr uint32_t {key} = {};\n",
                        format_unsigned(u)
                    ));
                } else {
                    out.push_str(&format!("inline constexpr uint64_t {key} = 0x{u:x}ULL;\n"));
                }
            } else if let Some(i) = n.as_i64() {
                if i >= i32::MIN as i64 && i <= i32::MAX as i64 {
                    let lit = if i == i32::MIN as i64 {
                        "(-2147483647 - 1)".to_string()
                    } else {
                        format!("{i}")
                    };
                    out.push_str(&format!("inline constexpr int32_t {key} = {lit};\n"));
                } else {
                    let lit = if i == i64::MIN {
                        "(-9223372036854775807LL - 1)".to_string()
                    } else {
                        format!("{i}LL")
                    };
                    out.push_str(&format!("inline constexpr int64_t {key} = {lit};\n"));
                }
            } else {
                anyhow::bail!("Unsupported numeric constant '{key}': {n}");
            }
        }
        Value::Bool(b) => {
            out.push_str(&format!("inline constexpr bool {key} = {b};\n"));
        }
        Value::String(s) => {
            let escaped = escape_cpp_string(s);
            if s.contains('\0') {
                out.push_str(&format!(
                    "inline constexpr ::std::string_view {key} = ::std::string_view({escaped}, {});\n",
                    s.len()
                ));
            } else {
                out.push_str(&format!("inline constexpr ::std::string_view {key} = {escaped};\n"));
            }
        }
        other => {
            anyhow::bail!("Unsupported constant value for '{key}': {other}");
        }
    }
    Ok(())
}

fn emit_rust_nodes(
    out: &mut String,
    nodes: &BTreeMap<String, ConstantNode<'_>>,
    indent: usize,
) -> Result<(), anyhow::Error> {
    let pad = "    ".repeat(indent);
    let mut prev_was_namespace = false;
    for (idx, (key, node)) in nodes.iter().enumerate() {
        match node {
            ConstantNode::Leaf(value) => {
                validate_rust_constant_ident(key, "constant")?;
                if prev_was_namespace {
                    out.push('\n');
                }
                emit_rust_leaf(out, &pad, key, value)?;
                prev_was_namespace = false;
            }
            ConstantNode::Namespace(children) => {
                validate_rust_constant_ident(key, "module")?;
                if idx > 0 {
                    out.push('\n');
                }
                out.push_str(&format!("{pad}pub mod {key} {{\n"));
                emit_rust_nodes(out, children, indent + 1)?;
                out.push_str(&format!("{pad}}}\n"));
                prev_was_namespace = true;
            }
        }
    }
    Ok(())
}

fn emit_rust_leaf(
    out: &mut String,
    pad: &str,
    key: &str,
    value: &Value,
) -> Result<(), anyhow::Error> {
    match value {
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                if u <= u32::MAX as u64 {
                    out.push_str(&format!("{pad}pub const {key}: u32 = {};\n", format_unsigned(u)));
                } else {
                    out.push_str(&format!("{pad}pub const {key}: u64 = 0x{u:x};\n"));
                }
            } else if let Some(i) = n.as_i64() {
                if i >= i32::MIN as i64 && i <= i32::MAX as i64 {
                    out.push_str(&format!("{pad}pub const {key}: i32 = {i};\n"));
                } else {
                    out.push_str(&format!("{pad}pub const {key}: i64 = {i};\n"));
                }
            } else {
                anyhow::bail!("Unsupported numeric constant '{key}': {n}");
            }
        }
        Value::Bool(b) => {
            out.push_str(&format!("{pad}pub const {key}: bool = {b};\n"));
        }
        Value::String(s) => {
            out.push_str(&format!("{pad}pub const {key}: &str = {s:?};\n"));
        }
        other => {
            anyhow::bail!("Unsupported constant value for '{key}': {other}");
        }
    }
    Ok(())
}

fn write_output_file(path: &Path, contents: &str) -> Result<(), anyhow::Error> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create parent directory for {}", path.display()))?;
    }
    std::fs::write(path, contents).with_context(|| format!("Failed to write {}", path.display()))
}

/// Generates C++ header and/or Rust source files from a DML constants file
/// (and any transitively included `.dml` constant shards).
pub fn generate_constants(
    args: &crate::GenerateConstantsArgs,
    year: &str,
) -> Result<(), anyhow::Error> {
    if args.h_output.is_none() && args.rs_output.is_none() {
        anyhow::bail!("generate-constants requires at least one of --h-output or --rs-output");
    }
    if let Some(header_path) = &args.header_path {
        validate_header_path(header_path)?;
    }
    if let Some(guard) = &args.include_guard {
        validate_cpp_include_guard(guard)?;
    }

    let input_path = Path::new(&args.input_file);
    let include_opts =
        IncludeOptions { includeroot: args.includeroot.as_deref(), includepath: &args.includepath };
    let mut table = ConstantTable::default();
    let mut visiting = HashSet::new();
    let mut processed = HashSet::new();
    let mut included_deps = Vec::new();
    table.load_dml_root(
        input_path,
        &include_opts,
        &mut visiting,
        &mut processed,
        &mut included_deps,
    )?;

    let h_code = if let Some(h_output) = &args.h_output {
        let include_guard = match &args.include_guard {
            Some(guard) => guard.clone(),
            None => {
                let guard_source = args.header_path.as_deref().unwrap_or(h_output.as_str());
                derive_include_guard(guard_source)?
            }
        };
        let namespace = args.namespace.as_deref().unwrap_or("dml");
        Some((h_output.as_str(), table.generate_cpp_constants(namespace, &include_guard, year)?))
    } else {
        None
    };

    let rs_code = if let Some(rs_output) = &args.rs_output {
        Some((rs_output.as_str(), table.generate_rust_constants(year)?))
    } else {
        None
    };

    if let Some((h_output, code)) = h_code {
        write_output_file(Path::new(h_output), &code)
            .with_context(|| format!("Failed to write C++ constants header {h_output}"))?;
    }

    if let Some((rs_output, code)) = rs_code {
        write_output_file(Path::new(rs_output), &code)
            .with_context(|| format!("Failed to write Rust constants file {rs_output}"))?;
    }

    if let Some(depfile) = &args.depfile {
        let primary_output = args
            .h_output
            .as_deref()
            .or(args.rs_output.as_deref())
            .ok_or_else(|| anyhow::anyhow!("--depfile requires at least one output path"))?;
        write_depfile(depfile, Path::new(primary_output), &included_deps)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn test_flat_nested_hex_strings_and_bools() {
        let raw: Value = serde_json5::from_str(
            r#"{
                AX88179_PID: 0x1790,
                NEG_INT: -7,
                ENABLED: true,
                LABEL: "gpio-a",
                DOLLAR_STR: "$literal",
                g12b_clk: {
                    AUDIO: 0x1000b,
                },
                pci: {
                    VID: {
                        INTEL: 0x8086,
                    },
                    nested: {
                        DEEP_FLAG: false,
                    },
                },
            }"#,
        )
        .unwrap();

        let mut table = ConstantTable::default();
        table.merge_value(&raw, "inline.dml").unwrap();

        let mut target = json!({
            "pid": "AX88179_PID",
            "neg": "NEG_INT",
            "clk": "g12b_clk.AUDIO",
            "enabled": "ENABLED",
            "label": "LABEL",
            "dollar": "DOLLAR_STR",
            "vid": "pci.VID.INTEL",
            "deep": "pci.nested.DEEP_FLAG",
            "list": ["g12b_clk.AUDIO", "pci.VID.INTEL", "plain"],
            "unchanged_num": 99,
            "unchanged_bool": true,
            "unchanged_null": null,
        });
        table.resolve_value(&mut target).unwrap();

        assert_eq!(
            target,
            json!({
                "pid": 6032,
                "neg": -7,
                "clk": 65547,
                "enabled": true,
                "label": "gpio-a",
                "dollar": "$literal",
                "vid": 32902,
                "deep": false,
                "list": [65547, 32902, "plain"],
                "unchanged_num": 99,
                "unchanged_bool": true,
                "unchanged_null": null,
            })
        );
    }

    #[test]
    fn test_non_constant_strings_pass_through_untouched() {
        let mut table = ConstantTable::default();
        table
            .merge_value(
                &json!({
                    "pci": { "VID": { "GOOGLE": 0x1ae0 } },
                    "usb": { "VID": { "ASIX": 0x0b95 } },
                }),
                "shared.constants.dml",
            )
            .unwrap();

        let mut target = json!({
            "service": "fuchsia.hardware.pci.Service",
            "protocol": "fuchsia.acpi.BIND_PROTOCOL.DEVICE",
            "compat": "amlogic,g12b-clk",
            "bare_pci": "pci",
            "bare_usb": "usb",
            "plain_dollar": "$not_special",
        });
        let expected = target.clone();

        table.resolve_value(&mut target).unwrap();
        assert_eq!(target, expected);
    }

    #[test]
    fn test_namespace_typo_and_namespace_as_value_errors() {
        let mut table = ConstantTable::default();
        table
            .merge_value(
                &json!({
                    "pci": {
                        "VID": {
                            "GOOGLE": 0x1ae0,
                        },
                    },
                }),
                "pci.constants.dml",
            )
            .unwrap();

        // Typo in leaf namespace reports deepest matching namespace.
        let mut leaf_typo = json!({ "vid": "pci.VID.GOOGEL" });
        let err = table.resolve_value(&mut leaf_typo).unwrap_err().to_string();
        assert!(
            err.contains("Undefined constant 'pci.VID.GOOGEL' in constant namespace 'pci.VID'"),
            "Unexpected error: {err}"
        );

        // Typo in intermediate segment reports parent namespace.
        let mut parent_typo = json!({ "vid": "pci.TYPO.GOOGLE" });
        let err = table.resolve_value(&mut parent_typo).unwrap_err().to_string();
        assert!(
            err.contains("Undefined constant 'pci.TYPO.GOOGLE' in constant namespace 'pci'"),
            "Unexpected error: {err}"
        );

        // Referencing a qualified namespace as a scalar value fails.
        let mut ns_as_val = json!({ "vid": "pci.VID" });
        let err = table.resolve_value(&mut ns_as_val).unwrap_err().to_string();
        assert!(
            err.contains("'pci.VID' is a constant namespace, not a scalar constant"),
            "Unexpected error: {err}"
        );
    }

    #[test]
    fn test_bare_fuchsia_prefix_exception() {
        let mut table = ConstantTable::default();
        table
            .merge_value(
                &json!({
                    "fuchsia": {
                        "custom": {
                            "FOO": 1,
                        },
                    },
                }),
                "fuchsia_custom.dml",
            )
            .unwrap();

        // Standard fuchsia.* identifiers pass through untouched even when a
        // fuchsia.* constant namespace exists.
        let mut valid = json!({
            "protocol": "fuchsia.acpi.BIND_PROTOCOL.DEVICE",
            "service": "fuchsia.hardware.pci.Service",
            "custom": "fuchsia.custom.FOO",
        });
        table.resolve_value(&mut valid).unwrap();
        assert_eq!(valid["protocol"], json!("fuchsia.acpi.BIND_PROTOCOL.DEVICE"));
        assert_eq!(valid["service"], json!("fuchsia.hardware.pci.Service"));
        assert_eq!(valid["custom"], json!(1));

        // Typos under fuchsia.custom.* are still caught cleanly.
        let mut typo = json!({ "custom": "fuchsia.custom.BAR" });
        let err = table.resolve_value(&mut typo).unwrap_err().to_string();
        assert!(
            err.contains(
                "Undefined constant 'fuchsia.custom.BAR' in constant namespace 'fuchsia.custom'"
            ),
            "Unexpected error: {err}"
        );

        // Qualified namespace fuchsia.custom used as a value is rejected.
        let mut ns_val = json!({ "custom": "fuchsia.custom" });
        let err = table.resolve_value(&mut ns_val).unwrap_err().to_string();
        assert!(
            err.contains("'fuchsia.custom' is a constant namespace, not a scalar constant"),
            "Unexpected error: {err}"
        );
    }

    #[test]
    fn test_namespace_vs_leaf_conflicts() {
        // Scalar first, then namespace.
        let mut scalar_first = ConstantTable::default();
        scalar_first.merge_value(&json!({ "pci": 1 }), "a.dml").unwrap();
        let err = scalar_first
            .merge_value(&json!({ "pci": { "VID": 2 } }), "b.dml")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("pci")
                && err.contains("already defined as a scalar value")
                && err.contains("b.dml"),
            "Unexpected error: {err}"
        );

        // Nested scalar first, then namespace.
        let mut nested_scalar = ConstantTable::default();
        nested_scalar.merge_value(&json!({ "pci": { "VID": 1 } }), "a.dml").unwrap();
        let err = nested_scalar
            .merge_value(&json!({ "pci": { "VID": { "GOOGLE": 2 } } }), "b.dml")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("pci.VID")
                && err.contains("already defined as a scalar value")
                && err.contains("b.dml"),
            "Unexpected error: {err}"
        );

        // Namespace first, then scalar (both top-level and nested).
        let mut ns_first = ConstantTable::default();
        ns_first.merge_value(&json!({ "pci": { "VID": { "GOOGLE": 1 } } }), "a.dml").unwrap();
        let err = ns_first.merge_value(&json!({ "pci": 2 }), "b.dml").unwrap_err().to_string();
        assert!(
            err.contains("pci")
                && err.contains("already defined as a namespace")
                && err.contains("b.dml"),
            "Unexpected error: {err}"
        );

        let err =
            ns_first.merge_value(&json!({ "pci": { "VID": 2 } }), "c.dml").unwrap_err().to_string();
        assert!(
            err.contains("pci.VID")
                && err.contains("already defined as a namespace")
                && err.contains("c.dml"),
            "Unexpected error: {err}"
        );
    }

    #[test]
    fn test_single_pass_resolution() {
        let mut table = ConstantTable::default();
        table.merge_value(&json!({ "A": "B", "B": 1 }), "single_pass.dml").unwrap();

        let mut target = json!({
            "first": "A",
            "second": "B",
        });
        table.resolve_value(&mut target).unwrap();
        assert_eq!(target["first"], json!("B"));
        assert_eq!(target["second"], json!(1));
    }

    #[test]
    fn test_idempotent_and_conflicting_duplicates() {
        let mut table = ConstantTable::default();
        let first: Value = serde_json5::from_str(r#"{ clk: { AUDIO: 0x1000b } }"#).unwrap();
        let same: Value = serde_json5::from_str(r#"{ clk: { AUDIO: 65547 } }"#).unwrap();
        let conflict: Value = serde_json5::from_str(r#"{ clk: { AUDIO: 0x1000c } }"#).unwrap();

        table.merge_value(&first, "a.dml").unwrap();
        table.merge_value(&same, "b.dml").unwrap();

        let err = table.merge_value(&conflict, "c.dml").unwrap_err().to_string();
        assert!(err.contains("clk.AUDIO"), "Expected key in error, got: {err}");
        assert!(err.contains("65547"), "Expected existing value in error, got: {err}");
        assert!(err.contains("65548"), "Expected new value in error, got: {err}");
        assert!(err.contains("c.dml"), "Expected source in error, got: {err}");
    }

    #[test]
    fn test_invalid_key_segments() {
        for bad_key in ["", "a.b", "1foo", "$x", "a b", "a-b"] {
            let mut map = serde_json::Map::new();
            map.insert(bad_key.to_string(), json!(1));
            let mut table = ConstantTable::default();
            let err = table.merge_map(&map, "bad.dml").unwrap_err().to_string();
            assert!(
                err.contains("Invalid constant key segment") && err.contains("bad.dml"),
                "Expected invalid key segment error for {bad_key:?}, got: {err}"
            );
        }

        // Nested invalid key segment is also rejected.
        let mut inner = serde_json::Map::new();
        inner.insert("2bad".to_string(), json!(1));
        let mut outer = serde_json::Map::new();
        outer.insert("valid_ns".to_string(), Value::Object(inner));
        let mut table = ConstantTable::default();
        let err = table.merge_map(&outer, "nested.dml").unwrap_err().to_string();
        assert!(err.contains("2bad") && err.contains("nested.dml"), "Unexpected error: {err}");
    }

    #[test]
    fn test_empty_namespace_error() {
        let mut table = ConstantTable::default();

        // Top-level empty constants object is allowed.
        table.merge_value(&json!({}), "empty_root.dml").unwrap();

        // Empty nested namespace is rejected.
        let err = table.merge_value(&json!({ "ns": {} }), "empty_ns.dml").unwrap_err().to_string();
        assert!(
            err.contains("Empty constant namespace 'ns' in empty_ns.dml"),
            "Unexpected error: {err}"
        );

        let err = table
            .merge_value(&json!({ "a": { "b": {} } }), "deep_empty.dml")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Empty constant namespace 'a.b' in deep_empty.dml"),
            "Unexpected error: {err}"
        );
    }

    #[test]
    fn test_disallowed_leaf_types_and_non_object_constants() {
        let mut table = ConstantTable::default();

        // Non-object top-level constants.
        let err = table.merge_value(&json!([1, 2]), "non_obj.dml").unwrap_err().to_string();
        assert!(err.contains("non_obj.dml"), "Unexpected error: {err}");

        // Array leaf.
        let err = table.merge_value(&json!({ "A": [1, 2] }), "arr.dml").unwrap_err().to_string();
        assert!(err.contains("A") && err.contains("arr.dml"), "Unexpected error: {err}");

        // Null leaf.
        let err = table.merge_value(&json!({ "N": null }), "null.dml").unwrap_err().to_string();
        assert!(err.contains("N") && err.contains("null.dml"), "Unexpected error: {err}");

        // Float leaf (both fractional and .0).
        let float_val: Value = serde_json5::from_str(r#"{ F: 1.5 }"#).unwrap();
        let err = table.merge_value(&float_val, "float.dml").unwrap_err().to_string();
        assert!(
            err.contains("Floating-point") && err.contains("float.dml"),
            "Unexpected error: {err}"
        );

        let float_zero: Value = serde_json5::from_str(r#"{ F0: 1.0 }"#).unwrap();
        let err = table.merge_value(&float_zero, "float0.dml").unwrap_err().to_string();
        assert!(
            err.contains("Floating-point") && err.contains("float0.dml"),
            "Unexpected error: {err}"
        );
    }

    #[test]
    fn test_resolve_include_path() {
        let temp_dir = std::env::temp_dir().join("test_temp_constants_resolve_include");
        let _ = fs::remove_dir_all(&temp_dir);
        let root_dir = temp_dir.join("repo");
        let sdk_lib_dir = root_dir.join("sdk/lib");
        let driver_meta = root_dir.join("src/driver/meta");
        fs::create_dir_all(sdk_lib_dir.join("driver/dml")).unwrap();
        fs::create_dir_all(&driver_meta).unwrap();

        let including_file = driver_meta.join("driver.dml");
        let local_file = driver_meta.join("local.constants.dml");
        let shadowed_in_sdk = sdk_lib_dir.join("local.constants.dml");
        let sdk_pci = sdk_lib_dir.join("driver/dml/pci.constants.dml");

        fs::write(&including_file, "{}").unwrap();
        fs::write(&local_file, "{ constants: {} }").unwrap();
        fs::write(&shadowed_in_sdk, "{ constants: {} }").unwrap();
        fs::write(&sdk_pci, "{ constants: {} }").unwrap();

        let includepath = vec![sdk_lib_dir.clone()];
        let opts = IncludeOptions { includeroot: Some(&root_dir), includepath: &includepath };

        // Relative to including file takes precedence over includepath.
        assert_eq!(
            resolve_include_path("local.constants.dml", &including_file, &opts).unwrap(),
            local_file
        );

        // Search path resolves sdk/lib-relative includes.
        assert_eq!(
            resolve_include_path("driver/dml/pci.constants.dml", &including_file, &opts).unwrap(),
            sdk_pci
        );

        // '//'-prefixed includes resolve against --includeroot.
        assert_eq!(
            resolve_include_path("//sdk/lib/driver/dml/pci.constants.dml", &including_file, &opts)
                .unwrap(),
            sdk_pci
        );

        // '//'-prefixed include without --includeroot returns a clear error.
        let no_root_opts = IncludeOptions { includeroot: None, includepath: &includepath };
        let err = resolve_include_path(
            "//sdk/lib/driver/dml/pci.constants.dml",
            &including_file,
            &no_root_opts,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("--includeroot was not specified"), "Unexpected error: {err}");

        // Non-existent relative include falls back to path relative to including file.
        assert_eq!(
            resolve_include_path("missing.constants.dml", &including_file, &opts).unwrap(),
            driver_meta.join("missing.constants.dml")
        );

        // Relative root/prefix paths are NOT canonicalized (preserving Ninja depfiles).
        let rel_opts = IncludeOptions {
            includeroot: Some(Path::new("../..")),
            includepath: &[PathBuf::from("../../sdk/lib")],
        };
        assert_eq!(
            resolve_include_path(
                "//sdk/lib/driver/dml/pci.constants.dml",
                Path::new("../../src/driver/meta/driver.dml"),
                &rel_opts
            )
            .unwrap(),
            PathBuf::from("../../sdk/lib/driver/dml/pci.constants.dml")
        );

        // Host-absolute and malformed '//'-rooted paths are rejected.
        let err =
            resolve_include_path("/etc/foo.dml", &including_file, &opts).unwrap_err().to_string();
        assert!(err.contains("Absolute include path"), "Unexpected error: {err}");

        let err =
            resolve_include_path("///etc/foo.dml", &including_file, &opts).unwrap_err().to_string();
        assert!(err.contains("Invalid '//'-rooted include path"), "Unexpected error: {err}");

        let err = resolve_include_path("//", &including_file, &opts).unwrap_err().to_string();
        assert!(err.contains("Invalid '//'-rooted include path"), "Unexpected error: {err}");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_load_dml_include_nested_diamond_circular_and_errors() {
        let temp_dir = std::env::temp_dir().join("test_temp_constants_load_dml_include");
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let common_path = temp_dir.join("common.constants.dml");
        let left_path = temp_dir.join("left.constants.dml");
        let right_path = temp_dir.join("right.constants.dml");
        let top_path = temp_dir.join("top.constants.dml");

        fs::write(&common_path, r#"{ constants: { common: { BASE: 1 } } }"#).unwrap();
        fs::write(
            &left_path,
            r#"{ include: [ "common.constants.dml" ], constants: { pci: { INTEL: 0x8086 } } }"#,
        )
        .unwrap();
        fs::write(
            &right_path,
            r#"{ include: [ "common.constants.dml" ], constants: { usb: { GOOGLE: 0x18d1 } } }"#,
        )
        .unwrap();
        fs::write(&top_path, r#"{ include: [ "left.constants.dml", "right.constants.dml" ] }"#)
            .unwrap();

        let opts = IncludeOptions::default();
        let mut table = ConstantTable::default();
        let mut visiting = HashSet::new();
        let mut processed = HashSet::new();
        let mut deps = Vec::new();
        table.load_dml_include(&top_path, &opts, &mut visiting, &mut processed, &mut deps).unwrap();

        let mut target = json!(["common.BASE", "pci.INTEL", "usb.GOOGLE"]);
        table.resolve_value(&mut target).unwrap();
        assert_eq!(target, json!([1, 0x8086, 0x18d1]));
        // common.constants.dml is deduplicated across diamond include.
        assert_eq!(deps, vec![top_path, left_path, common_path, right_path]);

        // Unknown top-level field is rejected.
        let invalid_path = temp_dir.join("invalid.constants.dml");
        fs::write(&invalid_path, r#"{ constants: { A: 1 }, name: "unexpected_field" }"#).unwrap();
        let err = format!(
            "{:#}",
            table
                .load_dml_include(
                    &invalid_path,
                    &opts,
                    &mut HashSet::new(),
                    &mut HashSet::new(),
                    &mut Vec::new()
                )
                .unwrap_err()
        );
        assert!(err.contains("unknown field `name`"), "Unexpected error: {err}");

        // Non-.dml include inside a constants shard is rejected.
        let non_dml_inc = temp_dir.join("bad_inc.constants.dml");
        fs::write(&non_dml_inc, r#"{ include: [ "driver.shard.cml" ] }"#).unwrap();
        let err = table
            .load_dml_include(
                &non_dml_inc,
                &opts,
                &mut HashSet::new(),
                &mut HashSet::new(),
                &mut Vec::new(),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot include non-DML file"), "Unexpected error: {err}");

        // Circular include is rejected.
        let cyc_a = temp_dir.join("cyc_a.constants.dml");
        let cyc_b = temp_dir.join("cyc_b.constants.dml");
        fs::write(&cyc_a, r#"{ include: [ "cyc_b.constants.dml" ] }"#).unwrap();
        fs::write(&cyc_b, r#"{ include: [ "cyc_a.constants.dml" ] }"#).unwrap();
        let err = table
            .load_dml_include(
                &cyc_a,
                &opts,
                &mut HashSet::new(),
                &mut HashSet::new(),
                &mut Vec::new(),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("Circular include detected"), "Unexpected error: {err}");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_write_depfile() {
        let temp_dir = std::env::temp_dir().join("test_temp_constants_write_depfile");
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let depfile = temp_dir.join("nested/out.d");
        write_depfile(
            &depfile,
            Path::new("gen/foo.h"),
            &[
                PathBuf::from("../../sdk/lib/driver/dml/pci.constants.dml"),
                PathBuf::from("../../a/b.dml"),
                PathBuf::from("../../sdk/lib/driver/dml/pci.constants.dml"),
            ],
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&depfile).unwrap(),
            "gen/foo.h: ../../sdk/lib/driver/dml/pci.constants.dml ../../a/b.dml\n"
        );

        let empty_depfile = temp_dir.join("empty.d");
        write_depfile(&empty_depfile, Path::new("gen/bar.h"), &[]).unwrap();
        assert_eq!(fs::read_to_string(&empty_depfile).unwrap(), "gen/bar.h:\n");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_resolve_value_skips_schema() {
        let mut table = ConstantTable::default();
        table
            .merge_value(
                &json!({
                    "VAL": 7,
                    "ns": { "OK": 1 },
                }),
                "test.dml",
            )
            .unwrap();

        let mut target = json!({
            "schema": {
                "$schema": "http://json-schema.org/draft-07/schema#",
                "title": "VAL",
                "description": "ns.UNDEF_IN_SCHEMA",
            },
            "actual": "VAL",
        });

        table.resolve_value(&mut target).unwrap();

        assert_eq!(target["schema"]["title"], json!("VAL"));
        assert_eq!(target["schema"]["description"], json!("ns.UNDEF_IN_SCHEMA"));
        assert_eq!(target["actual"], json!(7));
    }

    #[test]
    fn test_scoped_driver_dml_resolution() {
        let mut table = ConstantTable::default();
        table
            .merge_value(
                &json!({
                    "nvme": 1,
                    "AUDIO": 0x1000b,
                    "pci": {
                        "VID": {
                            "GOOGLE": 0x1ae0,
                        },
                    },
                }),
                "driver.dml",
            )
            .unwrap();

        let mut driver = json!({
            "name": "nvme",
            "composite_name": "nvme",
            "include": ["nvme"],
            "constants": { "X": "nvme" },
            "capabilities": [{ "service": "nvme" }],
            "expose": [{ "service": "nvme", "from": "self" }],
            "config": { "nvme": "AUDIO" },
            "facets": { "nvme": "AUDIO" },
            "program": {
                "binary": "nvme",
                "driver_name": "nvme",
                "bind": {
                    "composite_name": "nvme",
                    "primary": {
                        "node": "nvme",
                        "pci": {
                            "vid": "pci.VID.GOOGLE",
                            "did": "AUDIO",
                        },
                        "one_of": [
                            { "id": "AUDIO" },
                        ],
                    },
                    "one_of": [
                        {
                            "pci": {
                                "vid": "pci.VID.GOOGLE",
                                "did": "nvme",
                            },
                        },
                    ],
                },
            },
            "use": [
                {
                    "name": "nvme",
                    "service": "nvme",
                    "bind": {
                        "pci": { "vid": "pci.VID.GOOGLE" },
                    },
                    "constraints": {
                        "clock_id": "AUDIO",
                    },
                },
            ],
        });

        table.resolve_driver_dml(&mut driver).unwrap();

        // Structural fields remain untouched despite colliding constant names.
        assert_eq!(driver["name"], json!("nvme"));
        assert_eq!(driver["composite_name"], json!("nvme"));
        assert_eq!(driver["include"], json!(["nvme"]));
        assert_eq!(driver["constants"]["X"], json!("nvme"));
        assert_eq!(driver["capabilities"][0]["service"], json!("nvme"));
        assert_eq!(driver["expose"][0]["service"], json!("nvme"));
        assert_eq!(driver["config"]["nvme"], json!("AUDIO"));
        assert_eq!(driver["facets"]["nvme"], json!("AUDIO"));
        assert_eq!(driver["program"]["binary"], json!("nvme"));
        assert_eq!(driver["program"]["driver_name"], json!("nvme"));
        assert_eq!(driver["program"]["bind"]["composite_name"], json!("nvme"));
        assert_eq!(driver["program"]["bind"]["primary"]["node"], json!("nvme"));
        assert_eq!(driver["use"][0]["name"], json!("nvme"));
        assert_eq!(driver["use"][0]["service"], json!("nvme"));

        // Bind and constraint values are resolved.
        assert_eq!(driver["program"]["bind"]["primary"]["pci"]["vid"], json!(0x1ae0));
        assert_eq!(driver["program"]["bind"]["primary"]["pci"]["did"], json!(0x1000b));
        assert_eq!(driver["program"]["bind"]["primary"]["one_of"][0]["id"], json!(0x1000b));
        assert_eq!(driver["program"]["bind"]["one_of"][0]["pci"]["vid"], json!(0x1ae0));
        assert_eq!(driver["program"]["bind"]["one_of"][0]["pci"]["did"], json!(1));
        assert_eq!(driver["use"][0]["bind"]["pci"]["vid"], json!(0x1ae0));
        assert_eq!(driver["use"][0]["constraints"]["clock_id"], json!(0x1000b));

        // Non-object roots are ignored cleanly so serde reports the normal error.
        let mut non_object = json!(["not", "an", "object"]);
        table.resolve_driver_dml(&mut non_object).unwrap();
    }

    #[test]
    fn test_scoped_board_dml_resolution() {
        let mut table = ConstantTable::default();
        table
            .merge_value(
                &json!({
                    "AUDIO": 0x1000b,
                    "nvme": 1,
                    "SMMU_BASE": 0x12340000,
                    "COMPAT_STR": "amlogic,g12b-audio",
                    "HOST_USB": "#usb",
                    "BYTE_VAL": 42,
                }),
                "board.dml",
            )
            .unwrap();

        let mut board = json!({
            "name": "nvme",
            "composite_name": "nvme",
            "include": ["nvme"],
            "constants": { "X": "AUDIO" },
            "metadata_mappings": [{ "metadata_id": "nvme" }],
            "capabilities": [{ "service": "nvme" }],
            "expose": [{ "service": "nvme" }],
            "program": {
                "binary": "nvme",
                "bind": {
                    "vid": "AUDIO",
                },
            },
            "children": [
                {
                    "name": "nvme",
                    "url": "nvme",
                    "driver_host": "HOST_USB",
                    "id": "nvme",
                    "compatible": "COMPAT_STR",
                    "metadata": [
                        {
                            "id": "nvme",
                            "data": ["BYTE_VAL", 0],
                        },
                    ],
                },
            ],
            "iommus": [
                {
                    "name": "nvme",
                    "id": "nvme",
                    "arm_smmu": {
                        "base_address": "SMMU_BASE",
                    },
                },
            ],
            "offer": [
                {
                    "name": "nvme",
                    "from": "nvme",
                    "to": "nvme",
                    "service": "nvme",
                    "driver_config": "nvme",
                    "metadata": {
                        "id": "nvme",
                        "schema": { "title": "AUDIO" },
                        "controller_id": "nvme",
                        "pins": [{ "pin": "AUDIO" }],
                    },
                    "constraints": {
                        "clock_id": "AUDIO",
                    },
                    "properties": {
                        "bind_val": "AUDIO",
                    },
                    "payload_field": "AUDIO",
                },
            ],
            "offers": [
                {
                    "name": "nvme",
                    "to": "nvme",
                    "constraints": {
                        "legacy_id": "AUDIO",
                    },
                },
            ],
            "use": [
                {
                    "name": "nvme",
                    "service": "nvme",
                    "bind": {
                        "id": "AUDIO",
                    },
                    "constraints": {
                        "pin": "nvme",
                    },
                },
            ],
        });

        table.resolve_board_dml(&mut board).unwrap();

        // Structural identifiers remain untouched.
        assert_eq!(board["name"], json!("nvme"));
        assert_eq!(board["composite_name"], json!("nvme"));
        assert_eq!(board["include"], json!(["nvme"]));
        assert_eq!(board["constants"]["X"], json!("AUDIO"));
        assert_eq!(board["metadata_mappings"][0]["metadata_id"], json!("nvme"));
        assert_eq!(board["capabilities"][0]["service"], json!("nvme"));
        assert_eq!(board["expose"][0]["service"], json!("nvme"));
        assert_eq!(board["program"]["binary"], json!("nvme"));
        assert_eq!(board["children"][0]["name"], json!("nvme"));
        assert_eq!(board["children"][0]["url"], json!("nvme"));
        assert_eq!(board["children"][0]["metadata"][0]["id"], json!("nvme"));
        assert_eq!(board["iommus"][0]["name"], json!("nvme"));
        assert_eq!(board["offer"][0]["name"], json!("nvme"));
        assert_eq!(board["offer"][0]["from"], json!("nvme"));
        assert_eq!(board["offer"][0]["to"], json!("nvme"));
        assert_eq!(board["offer"][0]["service"], json!("nvme"));
        assert_eq!(board["offer"][0]["driver_config"], json!("nvme"));
        assert_eq!(board["offer"][0]["metadata"]["id"], json!("nvme"));
        assert_eq!(board["offer"][0]["metadata"]["schema"]["title"], json!("AUDIO"));
        assert_eq!(board["offers"][0]["name"], json!("nvme"));
        assert_eq!(board["offers"][0]["to"], json!("nvme"));
        assert_eq!(board["use"][0]["name"], json!("nvme"));
        assert_eq!(board["use"][0]["service"], json!("nvme"));

        // Data, bind, constraint, property, metadata payload, and driver_config fields are resolved.
        assert_eq!(board["program"]["bind"]["vid"], json!(0x1000b));
        assert_eq!(board["children"][0]["driver_host"], json!("#usb"));
        assert_eq!(board["children"][0]["id"], json!(1));
        assert_eq!(board["children"][0]["compatible"], json!("amlogic,g12b-audio"));
        assert_eq!(board["children"][0]["metadata"][0]["data"], json!([42, 0]));
        assert_eq!(board["iommus"][0]["id"], json!(1));
        assert_eq!(board["iommus"][0]["arm_smmu"]["base_address"], json!(0x12340000));
        assert_eq!(board["offer"][0]["metadata"]["controller_id"], json!(1));
        assert_eq!(board["offer"][0]["metadata"]["pins"][0]["pin"], json!(0x1000b));
        assert_eq!(board["offer"][0]["constraints"]["clock_id"], json!(0x1000b));
        assert_eq!(board["offer"][0]["properties"]["bind_val"], json!(0x1000b));
        assert_eq!(board["offer"][0]["payload_field"], json!(0x1000b));
        assert_eq!(board["offers"][0]["constraints"]["legacy_id"], json!(0x1000b));
        assert_eq!(board["use"][0]["bind"]["id"], json!(0x1000b));
        assert_eq!(board["use"][0]["constraints"]["pin"], json!(1));

        // Non-object roots are ignored cleanly.
        let mut non_object = json!(42);
        table.resolve_board_dml(&mut non_object).unwrap();
    }

    #[test]
    fn test_generate_cpp_and_rust_nested_and_flat_types() {
        let mut table = ConstantTable::default();
        table
            .merge_value(
                &json!({
                    "FLAT_SMALL": 0,
                    "FLAT_NINE": 9,
                    "FLAT_TEN": 10,
                    "FLAT_U32_MAX": u32::MAX,
                    "FLAT_U64": (u32::MAX as u64) + 1,
                    "FLAT_U64_MAX": u64::MAX,
                    "FLAT_NEG_I32": -7,
                    "FLAT_I32_MIN": i32::MIN,
                    "FLAT_NEG_I64": -5_000_000_000i64,
                    "FLAT_I64_MIN": i64::MIN,
                    "FLAG_TRUE": true,
                    "FLAG_FALSE": false,
                    "ESCAPED_STR": "a\"b\\c\nd\re\tf\x001\x01a",
                    "pci": {
                        "CLASS": {
                            "MASS_STORAGE": 1,
                            "UNASSIGNED": 0xff,
                        },
                        "VID": {
                            "GOOGLE": 0x1ae0,
                            "INTEL": 0x8086,
                        },
                    },
                }),
                "types.constants.dml",
            )
            .unwrap();

        let cpp = table.generate_cpp_constants("dml", "DML_TYPES_H_", "2026").unwrap();
        let expected_cpp = r#"// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.

#ifndef DML_TYPES_H_
#define DML_TYPES_H_

#include <cstdint>
#include <string_view>

namespace dml {

inline constexpr ::std::string_view ESCAPED_STR = ::std::string_view("a\"b\\c\nd\re\tf\0001\001a", 15);
inline constexpr bool FLAG_FALSE = false;
inline constexpr bool FLAG_TRUE = true;
inline constexpr int32_t FLAT_I32_MIN = (-2147483647 - 1);
inline constexpr int64_t FLAT_I64_MIN = (-9223372036854775807LL - 1);
inline constexpr int32_t FLAT_NEG_I32 = -7;
inline constexpr int64_t FLAT_NEG_I64 = -5000000000LL;
inline constexpr uint32_t FLAT_NINE = 9;
inline constexpr uint32_t FLAT_SMALL = 0;
inline constexpr uint32_t FLAT_TEN = 0xa;
inline constexpr uint32_t FLAT_U32_MAX = 0xffffffff;
inline constexpr uint64_t FLAT_U64 = 0x100000000ULL;
inline constexpr uint64_t FLAT_U64_MAX = 0xffffffffffffffffULL;

namespace pci {

namespace CLASS {

inline constexpr uint32_t MASS_STORAGE = 1;
inline constexpr uint32_t UNASSIGNED = 0xff;

}  // namespace CLASS

namespace VID {

inline constexpr uint32_t GOOGLE = 0x1ae0;
inline constexpr uint32_t INTEL = 0x8086;

}  // namespace VID

}  // namespace pci

}  // namespace dml

#endif  // DML_TYPES_H_
"#;
        assert_eq!(cpp, expected_cpp);

        let rs = table.generate_rust_constants("2026").unwrap();
        let expected_rs = r#"// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.

#![allow(dead_code, non_snake_case, non_upper_case_globals)]

pub const ESCAPED_STR: &str = "a\"b\\c\nd\re\tf\01\u{1}a";
pub const FLAG_FALSE: bool = false;
pub const FLAG_TRUE: bool = true;
pub const FLAT_I32_MIN: i32 = -2147483648;
pub const FLAT_I64_MIN: i64 = -9223372036854775808;
pub const FLAT_NEG_I32: i32 = -7;
pub const FLAT_NEG_I64: i64 = -5000000000;
pub const FLAT_NINE: u32 = 9;
pub const FLAT_SMALL: u32 = 0;
pub const FLAT_TEN: u32 = 0xa;
pub const FLAT_U32_MAX: u32 = 0xffffffff;
pub const FLAT_U64: u64 = 0x100000000;
pub const FLAT_U64_MAX: u64 = 0xffffffffffffffff;

pub mod pci {
    pub mod CLASS {
        pub const MASS_STORAGE: u32 = 1;
        pub const UNASSIGNED: u32 = 0xff;
    }

    pub mod VID {
        pub const GOOGLE: u32 = 0x1ae0;
        pub const INTEL: u32 = 0x8086;
    }
}
"#;
        assert_eq!(rs, expected_rs);
    }

    #[test]
    fn test_generate_cpp_minimal_headers_and_empty_table() {
        let empty = ConstantTable::default();
        assert_eq!(
            empty.generate_cpp_constants("dml", "EMPTY_H_", "2026").unwrap(),
            "// Copyright 2026 The Fuchsia Authors. All rights reserved.\n\
             // Use of this source code is governed by a BSD-style license that can be\n\
             // found in the LICENSE file.\n\
             \n\
             // WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.\n\
             \n\
             #ifndef EMPTY_H_\n\
             #define EMPTY_H_\n\
             \n\
             namespace dml {\n\
             \n\
             }  // namespace dml\n\
             \n\
             #endif  // EMPTY_H_\n"
        );
        assert_eq!(
            empty.generate_cpp_constants("", "EMPTY_NO_NS_H_", "2026").unwrap(),
            "// Copyright 2026 The Fuchsia Authors. All rights reserved.\n\
             // Use of this source code is governed by a BSD-style license that can be\n\
             // found in the LICENSE file.\n\
             \n\
             // WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.\n\
             \n\
             #ifndef EMPTY_NO_NS_H_\n\
             #define EMPTY_NO_NS_H_\n\
             \n\
             #endif  // EMPTY_NO_NS_H_\n"
        );
        assert_eq!(
            empty.generate_rust_constants("2026").unwrap(),
            "// Copyright 2026 The Fuchsia Authors. All rights reserved.\n\
             // Use of this source code is governed by a BSD-style license that can be\n\
             // found in the LICENSE file.\n\
             \n\
             // WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.\n\
             \n\
             #![allow(dead_code, non_snake_case, non_upper_case_globals)]\n"
        );

        let mut bool_only = ConstantTable::default();
        bool_only.merge_value(&json!({ "ENABLED": true }), "bool.dml").unwrap();
        let bool_cpp = bool_only.generate_cpp_constants("dml", "BOOL_H_", "2026").unwrap();
        assert!(!bool_cpp.contains("#include <cstdint>"));
        assert!(!bool_cpp.contains("#include <string_view>"));
        assert!(bool_cpp.contains("inline constexpr bool ENABLED = true;\n"));

        let mut str_only = ConstantTable::default();
        str_only.merge_value(&json!({ "COMPAT": "fuchsia,test" }), "str.dml").unwrap();
        let str_cpp = str_only.generate_cpp_constants("dml", "STR_H_", "2026").unwrap();
        assert!(!str_cpp.contains("#include <cstdint>"));
        assert!(str_cpp.contains("#include <string_view>\n"));
        assert!(
            str_cpp.contains("inline constexpr ::std::string_view COMPAT = \"fuchsia,test\";\n")
        );

        let mut int_only = ConstantTable::default();
        int_only.merge_value(&json!({ "ID": 4 }), "int.dml").unwrap();
        let int_cpp = int_only.generate_cpp_constants("dml", "INT_H_", "2026").unwrap();
        assert!(int_cpp.contains("#include <cstdint>\n"));
        assert!(!int_cpp.contains("#include <string_view>"));
    }

    #[test]
    fn test_generate_cpp_custom_namespaces_and_include_guards() {
        let mut table = ConstantTable::default();
        table
            .merge_value(
                &json!({
                    "A_FIRST": 1,
                    "B_NS": { "X": 2 },
                    "C_LAST": 3,
                }),
                "mixed.dml",
            )
            .unwrap();

        let multi_ns = table.generate_cpp_constants("my::ns", "CUSTOM_GUARD_H_", "2026").unwrap();
        assert_eq!(
            multi_ns,
            "// Copyright 2026 The Fuchsia Authors. All rights reserved.\n\
             // Use of this source code is governed by a BSD-style license that can be\n\
             // found in the LICENSE file.\n\
             \n\
             // WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.\n\
             \n\
             #ifndef CUSTOM_GUARD_H_\n\
             #define CUSTOM_GUARD_H_\n\
             \n\
             #include <cstdint>\n\
             \n\
             namespace my {\n\
             namespace ns {\n\
             \n\
             inline constexpr uint32_t A_FIRST = 1;\n\
             \n\
             namespace B_NS {\n\
             \n\
             inline constexpr uint32_t X = 2;\n\
             \n\
             }  // namespace B_NS\n\
             \n\
             inline constexpr uint32_t C_LAST = 3;\n\
             \n\
             }  // namespace ns\n\
             }  // namespace my\n\
             \n\
             #endif  // CUSTOM_GUARD_H_\n"
        );

        let mixed_rs = table.generate_rust_constants("2026").unwrap();
        let expected_mixed_rs = r#"// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.

#![allow(dead_code, non_snake_case, non_upper_case_globals)]

pub const A_FIRST: u32 = 1;

pub mod B_NS {
    pub const X: u32 = 2;
}

pub const C_LAST: u32 = 3;
"#;
        assert_eq!(mixed_rs, expected_mixed_rs);

        let mut single = ConstantTable::default();
        single.merge_value(&json!({ "VAL": 42 }), "single.dml").unwrap();
        assert_eq!(
            single.generate_cpp_constants("", "NO_NS_H_", "2026").unwrap(),
            "// Copyright 2026 The Fuchsia Authors. All rights reserved.\n\
             // Use of this source code is governed by a BSD-style license that can be\n\
             // found in the LICENSE file.\n\
             \n\
             // WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.\n\
             \n\
             #ifndef NO_NS_H_\n\
             #define NO_NS_H_\n\
             \n\
             #include <cstdint>\n\
             \n\
             inline constexpr uint32_t VAL = 0x2a;\n\
             \n\
             #endif  // NO_NS_H_\n"
        );

        assert_eq!(derive_include_guard("dml/pci.h").unwrap(), "DML_PCI_H_");
        assert_eq!(derive_include_guard("dml/foo--bar.h").unwrap(), "DML_FOO_BAR_H_");
        assert_eq!(derive_include_guard("/dml/foo.h").unwrap(), "DML_FOO_H_");
        assert_eq!(derive_include_guard("../escape.h").unwrap(), "ESCAPE_H_");
        assert_eq!(derive_include_guard("123/foo.h").unwrap(), "DML_123_FOO_H_");
        assert_eq!(derive_include_guard("123/foo-bar.h").unwrap(), "DML_123_FOO_BAR_H_");
        assert_eq!(derive_include_guard("already_").unwrap(), "ALREADY_");
        assert_eq!(derive_include_guard("already___").unwrap(), "ALREADY_");
        assert!(derive_include_guard("").is_err());
        assert!(derive_include_guard("///").is_err());
        assert!(derive_include_guard("___").is_err());

        for bad_ns in
            ["::bad", "bad::", "a::::b", "a:b", "123bad", "my-ns", "_", "class", "foo::namespace"]
        {
            let err =
                table.generate_cpp_constants(bad_ns, "OK_H_", "2026").unwrap_err().to_string();
            assert!(
                err.contains("Invalid C++ namespace segment"),
                "Expected namespace error for {bad_ns:?}, got: {err}"
            );
        }

        for bad_guard in ["", "1BAD", "BAD-GUARD", "BAD GUARD", "_", "_BAD", "__BAD", "BAD__GUARD"]
        {
            let err =
                table.generate_cpp_constants("dml", bad_guard, "2026").unwrap_err().to_string();
            assert!(
                err.contains("Invalid C++ include guard"),
                "Expected include guard error for {bad_guard:?}, got: {err}"
            );
        }
    }

    #[test]
    fn test_escape_cpp_string_trigraphs_and_embedded_nul() {
        assert_eq!(escape_cpp_string("a?b"), "\"a?b\"");
        assert_eq!(escape_cpp_string("??="), "\"?\\?=\"");
        assert_eq!(escape_cpp_string("??/"), "\"?\\?/\"");
        assert_eq!(escape_cpp_string("???="), "\"?\\?\\?=\"");
        assert_eq!(escape_cpp_string("????="), "\"?\\?\\?\\?=\"");
        for input in ["??=", "??/", "???=", "????=", "a??b??c", "??"] {
            let escaped = escape_cpp_string(input);
            assert!(
                !escaped.contains("??"),
                "Escaped literal {escaped} for {input:?} must not contain '??'"
            );
        }

        // Verify a nested DML namespace named `std` uses `::std::string_view`
        // and embedded NUL passes explicit byte length.
        let mut table = ConstantTable::default();
        table
            .merge_value(
                &json!({
                    "std": {
                        "PLAIN": "hello",
                        "TRIGRAPH": "???=",
                        "WITH_NUL": "ab\x00cd",
                    },
                }),
                "std_ns.constants.dml",
            )
            .unwrap();
        let cpp = table.generate_cpp_constants("dml", "DML_STD_NS_H_", "2026").unwrap();
        assert!(cpp.contains("namespace std {\n"));
        assert!(cpp.contains("inline constexpr ::std::string_view PLAIN = \"hello\";\n"));
        assert!(cpp.contains("inline constexpr ::std::string_view TRIGRAPH = \"?\\?\\?=\";\n"));
        assert!(cpp.contains(
            "inline constexpr ::std::string_view WITH_NUL = ::std::string_view(\"ab\\000cd\", 5);\n"
        ));
    }

    #[test]
    fn test_cpp_and_rust_keyword_and_underscore_validation() {
        // C++ keywords and "_" are allowed in ConstantTable (DML parsing),
        // rejected by C++ codegen (both leaves and namespaces), and C++-only
        // keywords remain valid in Rust codegen.
        for cpp_bad in ["class", "namespace", "and", "nullptr", "co_await", "int", "_"] {
            let mut leaf_table = ConstantTable::default();
            let mut map = serde_json::Map::new();
            map.insert(cpp_bad.to_string(), json!(1));
            leaf_table.merge_map(&map, "kw.dml").unwrap();
            let err =
                leaf_table.generate_cpp_constants("dml", "KW_H_", "2026").unwrap_err().to_string();
            assert!(
                err.contains("Invalid C++ constant identifier"),
                "Expected C++ leaf error for {cpp_bad:?}, got: {err}"
            );
            if cpp_bad != "_" {
                assert!(
                    leaf_table.generate_rust_constants("2026").is_ok(),
                    "C++-only keyword {cpp_bad:?} should not fail Rust codegen"
                );
            }

            let mut ns_table = ConstantTable::default();
            let mut outer = serde_json::Map::new();
            outer.insert(cpp_bad.to_string(), json!({ "VAL": 1 }));
            ns_table.merge_map(&outer, "kw_ns.dml").unwrap();
            let err =
                ns_table.generate_cpp_constants("dml", "KW_H_", "2026").unwrap_err().to_string();
            assert!(
                err.contains("Invalid C++ namespace identifier"),
                "Expected C++ namespace error for {cpp_bad:?}, got: {err}"
            );
        }

        // Rust 2024 keywords (including `gen`, `type`, `self`, `Self`, `crate`)
        // and "_" are allowed in ConstantTable, rejected by Rust codegen (both
        // leaves and modules), and Rust-only keywords remain valid in C++ codegen.
        for rust_bad in ["gen", "type", "self", "Self", "crate", "fn", "match", "yield", "_"] {
            let mut leaf_table = ConstantTable::default();
            let mut map = serde_json::Map::new();
            map.insert(rust_bad.to_string(), json!(1));
            leaf_table.merge_map(&map, "rkw.dml").unwrap();
            let err = leaf_table.generate_rust_constants("2026").unwrap_err().to_string();
            assert!(
                err.contains("Invalid Rust constant identifier"),
                "Expected Rust leaf error for {rust_bad:?}, got: {err}"
            );
            if rust_bad != "_" {
                assert!(
                    leaf_table.generate_cpp_constants("dml", "RKW_H_", "2026").is_ok(),
                    "Rust-only keyword {rust_bad:?} should not fail C++ codegen"
                );
            }

            let mut mod_table = ConstantTable::default();
            let mut outer = serde_json::Map::new();
            outer.insert(rust_bad.to_string(), json!({ "VAL": 1 }));
            mod_table.merge_map(&outer, "rkw_mod.dml").unwrap();
            let err = mod_table.generate_rust_constants("2026").unwrap_err().to_string();
            assert!(
                err.contains("Invalid Rust module identifier"),
                "Expected Rust module error for {rust_bad:?}, got: {err}"
            );
        }
    }

    #[test]
    fn test_validate_header_path() {
        for good in ["dml/pci.h", "pci.h", "a/b/c-1_2.h", "123/foo--bar.h"] {
            assert!(validate_header_path(good).is_ok(), "Expected {good:?} to be valid");
        }
        for bad in [
            "",
            "/dml/foo.h",
            "dml/foo.h/",
            "dml//foo.h",
            "dml\\foo.h",
            "./foo.h",
            "dml/./foo.h",
            "../escape.h",
            "dml/../escape.h",
            ".",
            "..",
        ] {
            let err = validate_header_path(bad).unwrap_err().to_string();
            assert!(
                err.contains("Invalid --header-path"),
                "Expected header_path error for {bad:?}, got: {err}"
            );
        }

        // Verify generate_constants rejects an invalid --header-path before writing files.
        let temp_dir = std::env::temp_dir().join("test_temp_bad_header_path");
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        let src = temp_dir.join("a.constants.dml");
        fs::write(&src, "{ constants: { X: 1 } }").unwrap();
        let h_out = temp_dir.join("out.h");
        let args = crate::GenerateConstantsArgs {
            input_file: src.to_string_lossy().to_string(),
            includeroot: None,
            includepath: vec![],
            depfile: None,
            h_output: Some(h_out.to_string_lossy().to_string()),
            namespace: None,
            include_guard: None,
            header_path: Some("../escape.h".to_string()),
            rs_output: None,
        };
        assert!(generate_constants(&args, "2026").is_err());
        assert!(!h_out.exists());
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_generate_constants_end_to_end_includes_and_depfile() {
        let temp_dir = std::env::temp_dir().join("test_temp_generate_constants_e2e");
        let _ = fs::remove_dir_all(&temp_dir);
        let root_dir = temp_dir.join("repo");
        let sdk_lib_dir = root_dir.join("sdk/lib");
        let local_dir = root_dir.join("src/board");
        fs::create_dir_all(sdk_lib_dir.join("driver/dml")).unwrap();
        fs::create_dir_all(&local_dir).unwrap();

        let shared_path = sdk_lib_dir.join("driver/dml/shared.constants.dml");
        let rooted_path = root_dir.join("src/common.constants.dml");
        let rel_path = local_dir.join("local.constants.dml");
        let entry_path = local_dir.join("board.constants.dml");

        fs::write(&shared_path, r#"{ constants: { shared: { BASE: 0x10 } } }"#).unwrap();
        fs::write(&rooted_path, r#"{ constants: { common: { WIDE: 4294967296 } } }"#).unwrap();
        fs::write(
            &rel_path,
            r#"{ include: [ "driver/dml/shared.constants.dml" ], constants: { local: { NEG: -5000000000 } } }"#,
        )
        .unwrap();
        fs::write(
            &entry_path,
            r#"{
                include: [
                    "local.constants.dml",
                    "//src/common.constants.dml",
                ],
                constants: {
                    board: {
                        ID: 7,
                    },
                },
            }"#,
        )
        .unwrap();

        let h_out = temp_dir.join("gen/include/dml/board.h");
        let rs_out = temp_dir.join("gen/rust/dml_board.rs");
        let depfile = temp_dir.join("gen/board.d");

        let args = crate::GenerateConstantsArgs {
            input_file: entry_path.to_string_lossy().to_string(),
            includeroot: Some(root_dir.clone()),
            includepath: vec![sdk_lib_dir.clone()],
            depfile: Some(depfile.clone()),
            h_output: Some(h_out.to_string_lossy().to_string()),
            namespace: None,
            include_guard: None,
            header_path: Some("dml/board.h".to_string()),
            rs_output: Some(rs_out.to_string_lossy().to_string()),
        };
        generate_constants(&args, "2026").unwrap();

        let h_content = fs::read_to_string(&h_out).unwrap();
        assert!(h_content.contains("#ifndef DML_BOARD_H_\n#define DML_BOARD_H_\n"));
        assert!(h_content.contains("namespace dml {\n"));
        assert!(h_content.contains("inline constexpr uint32_t ID = 7;\n"));
        assert!(h_content.contains("inline constexpr uint64_t WIDE = 0x100000000ULL;\n"));
        assert!(h_content.contains("inline constexpr int64_t NEG = -5000000000LL;\n"));
        assert!(h_content.contains("inline constexpr uint32_t BASE = 0x10;\n"));
        assert!(h_content.ends_with("#endif  // DML_BOARD_H_\n"));

        let rs_content = fs::read_to_string(&rs_out).unwrap();
        assert!(rs_content.contains("pub const ID: u32 = 7;\n"));
        assert!(rs_content.contains("pub const WIDE: u64 = 0x100000000;\n"));
        assert!(rs_content.contains("pub const NEG: i64 = -5000000000;\n"));
        assert!(rs_content.contains("pub const BASE: u32 = 0x10;\n"));

        // Depfile lists only transitively included files, not the root input file.
        let dep_content = fs::read_to_string(&depfile).unwrap();
        let expected_dep = format!(
            "{}: {} {} {}\n",
            h_out.display(),
            rel_path.display(),
            shared_path.display(),
            rooted_path.display(),
        );
        assert_eq!(dep_content, expected_dep);
        assert!(!dep_content.contains(&entry_path.display().to_string()));

        // Explicit --include-guard overrides --header-path.
        let h_override = temp_dir.join("gen/override.h");
        let override_args = crate::GenerateConstantsArgs {
            input_file: entry_path.to_string_lossy().to_string(),
            includeroot: Some(root_dir.clone()),
            includepath: vec![sdk_lib_dir.clone()],
            depfile: None,
            h_output: Some(h_override.to_string_lossy().to_string()),
            namespace: Some(String::new()),
            include_guard: Some("EXPLICIT_GUARD_H_".to_string()),
            header_path: Some("dml/ignored.h".to_string()),
            rs_output: None,
        };
        generate_constants(&override_args, "2026").unwrap();
        let h_override_content = fs::read_to_string(&h_override).unwrap();
        assert!(h_override_content.contains("#ifndef EXPLICIT_GUARD_H_\n"));
        assert!(!h_override_content.contains("namespace dml {"));

        // Rust-only invocation uses --rs-output as primary depfile target.
        let rs_only = temp_dir.join("gen/rust_only.rs");
        let rs_dep = temp_dir.join("gen/rust_only.d");
        let rs_args = crate::GenerateConstantsArgs {
            input_file: shared_path.to_string_lossy().to_string(),
            includeroot: None,
            includepath: vec![],
            depfile: Some(rs_dep.clone()),
            h_output: None,
            namespace: None,
            include_guard: None,
            header_path: None,
            rs_output: Some(rs_only.to_string_lossy().to_string()),
        };
        generate_constants(&rs_args, "2026").unwrap();
        assert_eq!(fs::read_to_string(&rs_dep).unwrap(), format!("{}:\n", rs_only.display()));

        // Missing both --h-output and --rs-output is an error.
        let no_out_args = crate::GenerateConstantsArgs {
            input_file: shared_path.to_string_lossy().to_string(),
            includeroot: None,
            includepath: vec![],
            depfile: None,
            h_output: None,
            namespace: None,
            include_guard: None,
            header_path: None,
            rs_output: None,
        };
        let err = generate_constants(&no_out_args, "2026").unwrap_err().to_string();
        assert!(
            err.contains("requires at least one of --h-output or --rs-output"),
            "Unexpected error: {err}"
        );

        // Invalid --namespace fails before writing --rs-output.
        let untouched_rs = temp_dir.join("gen/untouched.rs");
        let bad_ns_args = crate::GenerateConstantsArgs {
            input_file: shared_path.to_string_lossy().to_string(),
            includeroot: None,
            includepath: vec![],
            depfile: None,
            h_output: Some(temp_dir.join("gen/bad.h").to_string_lossy().to_string()),
            namespace: Some("bad-ns".to_string()),
            include_guard: None,
            header_path: None,
            rs_output: Some(untouched_rs.to_string_lossy().to_string()),
        };
        assert!(generate_constants(&bad_ns_args, "2026").is_err());
        assert!(!untouched_rs.exists());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_generate_constants_cli_args() {
        use argh::FromArgs;

        let parsed = crate::GenerateConstantsArgs::from_args(
            &["dmlc", "generate-constants"],
            &[
                "pci.constants.dml",
                "--includeroot",
                "/repo",
                "--includepath",
                "/repo/sdk/lib",
                "--includepath",
                "/repo/other",
                "--depfile",
                "out/pci.d",
                "--h-output",
                "out/dml/pci.h",
                "--header-path",
                "dml/pci.h",
                "--namespace",
                "",
                "--include-guard",
                "DML_PCI_H_",
                "--rs-output",
                "out/dml_pci.rs",
            ],
        )
        .unwrap();

        assert_eq!(parsed.input_file, "pci.constants.dml");
        assert_eq!(parsed.includeroot, Some(PathBuf::from("/repo")));
        assert_eq!(
            parsed.includepath,
            vec![PathBuf::from("/repo/sdk/lib"), PathBuf::from("/repo/other")]
        );
        assert_eq!(parsed.depfile, Some(PathBuf::from("out/pci.d")));
        assert_eq!(parsed.h_output.as_deref(), Some("out/dml/pci.h"));
        assert_eq!(parsed.header_path.as_deref(), Some("dml/pci.h"));
        assert_eq!(parsed.namespace.as_deref(), Some(""));
        assert_eq!(parsed.include_guard.as_deref(), Some("DML_PCI_H_"));
        assert_eq!(parsed.rs_output.as_deref(), Some("out/dml_pci.rs"));
    }
}
