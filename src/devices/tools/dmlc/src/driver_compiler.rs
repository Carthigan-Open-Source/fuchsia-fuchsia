// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::bind_generator::{
    AdditionalParentInfo, generate_bind_file, validate_no_shorthand_rules,
};
use crate::cml_generator::de_duplicate_use_entries;
use crate::constants::{IncludeOptions, write_depfile};
use crate::parser::*;
use crate::{CompileDriverArgs, cpp_generator, rust_generator};
use anyhow::Context;
use serde_json::Value;
use std::path::Path;

fn check_no_legacy_pci_fields(val: &Value) -> Result<(), anyhow::Error> {
    if let Some(obj) = val.as_object() {
        for key in ["pci_class", "pci_subclass", "pci_interface"] {
            if obj.contains_key(key) {
                anyhow::bail!(
                    "Legacy flat PCI field '{}' is no longer supported. Use structured 'pci: {{ ... }}' instead.",
                    key
                );
            }
        }
        if let Some(bind) = obj.get("bind").or_else(|| obj.get("requirements")) {
            check_no_legacy_pci_fields(bind)?;
        }
        if let Some(one_of) = obj.get("one_of").and_then(|v| v.as_array()) {
            for item in one_of {
                check_no_legacy_pci_fields(item)?;
            }
        }
    }
    Ok(())
}

/// Returns true if `s` names a synthetic init-step service (e.g. `fuchsia.gpio.Init`)
/// that is used only for bind ordering and must be excluded from runtime `.cml` `use:` entries.
pub(crate) fn is_init_step_service(s: &str) -> bool {
    s.strip_suffix(".Init").is_some_and(|ns| !ns.is_empty() && !ns.ends_with('.'))
}

/// Sets `node_name` to the parent's name for `match_name: true`, including in nested `one_of`
/// alternatives.
fn fill_match_name(bind: &mut DmlBind, parent_name: &str) {
    if bind.match_name == Some(true) && bind.node_name.is_none() {
        bind.node_name = Some(Value::String(parent_name.to_string()));
    }
    for alt in bind.one_of.iter_mut().flatten() {
        fill_match_name(alt, parent_name);
    }
}

pub fn compile_driver(args: &CompileDriverArgs, year: &str) -> Result<(), anyhow::Error> {
    let include_opts =
        IncludeOptions { includeroot: args.includeroot.as_deref(), includepath: &args.includepath };
    let (driver_dml, included_deps) =
        load_driver_dml_with_includes(Path::new(&args.input_file), &include_opts)?;
    let driver_name = &driver_dml.name;

    let mut parsed_schemas = parse_driver_schemas(&driver_dml)?;

    // Find legacy schemas for this driver
    let mut schema_defs = Vec::new();
    for cap_val in &driver_dml.capabilities {
        let Some(obj) = cap_val.as_object() else {
            continue;
        };
        if !obj.contains_key("metadata") {
            continue;
        }
        let cap: DriverCapability = serde_json::from_value(cap_val.clone()).context(
            "Failed to deserialize DriverCapability from capability containing metadata",
        )?;
        let Some(meta) = cap.constraints else {
            continue;
        };
        if meta.schema.is_some() {
            schema_defs.push(meta);
        }
    }
    for schema_def in &schema_defs {
        let config_id = schema_def.id().unwrap_or("config");
        let parsed_schema = parse_json_schema(schema_def.schema.as_ref().unwrap(), config_id)?;
        parsed_schemas.push(parsed_schema);
    }

    if !parsed_schemas.is_empty() {
        let namespace = args.namespace.as_deref().unwrap_or(driver_name);
        // The build names the generated files after its own driver name, which can differ from the
        // DML `name`, so include the header by its actual file name.
        let header_name = args
            .h_output
            .as_deref()
            .and_then(|path| Path::new(path).file_name())
            .and_then(|name| name.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{driver_name}_parser.h"));
        let (h_code, cc_code) = cpp_generator::generate_cpp_parser(
            &parsed_schemas,
            driver_name,
            namespace,
            &header_name,
            year,
        )?;
        if let Some(h_output) = &args.h_output {
            std::fs::write(h_output, h_code).context("Failed to write header file")?;
        }
        if let Some(cc_output) = &args.cc_output {
            std::fs::write(cc_output, cc_code).context("Failed to write source file")?;
        }
        if let Some(rs_output) = &args.rs_output {
            let rs_code = rust_generator::generate_rust_parser(&parsed_schemas, driver_name, year)?;
            std::fs::write(rs_output, rs_code).context("Failed to write Rust parser file")?;
        }
    } else {
        if let Some(h_output) = &args.h_output {
            std::fs::write(h_output, "").context("Failed to write stub header file")?;
        }
        if let Some(cc_output) = &args.cc_output {
            std::fs::write(cc_output, "").context("Failed to write stub source file")?;
        }
        if let Some(rs_output) = &args.rs_output {
            std::fs::write(rs_output, "").context("Failed to write stub Rust parser file")?;
        }
    }

    let mut bind_config = DmlBind::default();
    if let Some(comp_name) = &driver_dml.composite_name {
        bind_config.composite_name = Some(comp_name.clone());
    }
    let mut has_explicit_bind_block = false;
    // `program.bind: false` declares a driver without bind rules: no bind file is generated and
    // the CML has no `program.bind`.
    let mut has_bind_rules = true;
    if let Some(obj) = driver_dml.program.as_object() {
        if let Some(bind_val) = obj.get("requirements").or_else(|| obj.get("bind")) {
            if bind_val.is_string() {
                anyhow::bail!(
                    "DML does not support string 'program.bind'. Bind rules should be specified as a structured object or under 'use' for composite drivers."
                );
            }
            if *bind_val == Value::Bool(false) {
                has_bind_rules = false;
            } else if bind_val.is_boolean() {
                anyhow::bail!(
                    "'program.bind' (or 'program.requirements') accepts a structured object, or `false` for a driver without bind rules."
                );
            } else {
                check_no_legacy_pci_fields(bind_val)?;
                bind_config = serde_json::from_value(bind_val.clone())
                    .context("Failed to parse structured 'requirements' block in DML program")?;
                validate_no_shorthand_rules(&bind_config)?;
                if bind_config.protocol.is_none() {
                    if let Some(usb) = &bind_config.usb {
                        if let Some(bp) = &usb.bind_protocol {
                            bind_config.protocol = Some(Value::String(bp.clone()));
                        }
                    }
                }
                has_explicit_bind_block = true;
            }
        }
    }

    let mut additional_parents = Vec::new();
    let mut cleaned_use_entries = Vec::new();
    let mut primary_use_entry = None;

    for entry_val in &driver_dml.use_entries {
        check_no_legacy_pci_fields(entry_val)?;
        let mut entry = entry_val.clone();
        if let Some(obj) = entry.as_object_mut() {
            for key in ["service", "protocol"] {
                if let Some(name) = obj.get(key).and_then(|v| v.as_str()) {
                    if name.contains(".BIND_PROTOCOL.") {
                        return Err(anyhow::anyhow!(
                            "Capability '{}' contains '.BIND_PROTOCOL.'. Use 'banjo: \"{}\"' instead of '{}'.",
                            name,
                            name,
                            key
                        ));
                    }
                }
            }

            let optional = obj
                .get("availability")
                .and_then(|v| v.as_str())
                .map(|s| s == "optional")
                .unwrap_or(false);
            let primary = obj.remove("primary").and_then(|v| v.as_bool()).unwrap_or(false);
            let transport_val = obj.remove("transport");
            let bind_val = obj.remove("requirements").or_else(|| obj.remove("bind"));
            let generate_bind_rule = obj
                .remove("generate_bind_rule")
                .or_else(|| obj.remove("generate_bind_rules"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let banjo_name = obj.remove("banjo").and_then(|v| v.as_str().map(|s| s.to_string()));
            let is_banjo = banjo_name.is_some();
            let parent_val = obj.remove("name").or_else(|| obj.remove("instance_name"));
            if let Some(parent_val) = parent_val {
                if generate_bind_rule && let Some(parent_name) = parent_val.as_str() {
                    let service_name = obj
                        .get("service")
                        .or_else(|| obj.get("protocol"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());

                    if service_name.is_some() && is_banjo {
                        return Err(anyhow::anyhow!(
                            "A single 'use' entry cannot specify both 'banjo' and 'service'/'protocol'. Define separate 'use' entries with the same 'name' instead."
                        ));
                    }

                    if service_name.is_none() && !is_banjo && bind_val.is_none() {
                        return Err(anyhow::anyhow!(
                            "use entry with 'name' or 'instance_name' must specify a 'service', 'protocol', 'banjo', or 'bind'"
                        ));
                    }

                    let transport = transport_val
                        .and_then(|t| t.as_str().map(|s| s.to_string()))
                        .unwrap_or_else(|| {
                            if is_banjo { "Banjo".to_string() } else { "Zircon".to_string() }
                        });

                    if let Some(v) = &bind_val {
                        check_no_legacy_pci_fields(v)?;
                    }

                    let mut bind = bind_val
                        .map(|v| serde_json::from_value::<DmlBind>(v))
                        .transpose()
                        .context("Failed to parse 'bind' block in use entry")?;

                    if let Some(b) = &mut bind {
                        validate_no_shorthand_rules(b)?;
                        fill_match_name(b, parent_name);
                    }

                    if primary {
                        if has_explicit_bind_block {
                            return Err(anyhow::anyhow!(
                                "Cannot specify 'primary: true' in 'use' entry when 'program.requirements' is also present"
                            ));
                        }
                        if primary_use_entry.is_some() {
                            return Err(anyhow::anyhow!(
                                "Cannot specify 'primary: true' in multiple 'use' entries"
                            ));
                        }
                        primary_use_entry = Some((
                            parent_name.to_string(),
                            service_name.clone(),
                            banjo_name.clone(),
                            obj.get("service").is_some(), // is_service
                            transport.clone(),
                            bind.clone(),
                        ));
                    }

                    additional_parents.push(AdditionalParentInfo {
                        parent_name: parent_name.to_string(),
                        service_name,
                        banjo_name,
                        transport,
                        optional,
                        bind,
                    });
                }
            }
            let is_init_step =
                obj.get("service").and_then(|v| v.as_str()).is_some_and(is_init_step_service);
            let has_cml_fields = obj.iter().any(|(k, _)| {
                ![
                    "availability",
                    "bind",
                    "requirements",
                    "primary",
                    "name",
                    "instance_name",
                    "transport",
                    "generate_bind_rule",
                    "generate_bind_rules",
                ]
                .contains(&k.as_str())
            });
            if !is_init_step && !is_banjo && has_cml_fields && !obj.is_empty() {
                cleaned_use_entries.push(entry);
            }
        } else {
            cleaned_use_entries.push(entry_val.clone());
        }
    }

    if let Some((parent_name, service_or_proto, banjo_name, is_service, transport, bind)) =
        primary_use_entry
    {
        let (service, protocol) = if let Some(sop) = service_or_proto {
            if is_service {
                if sop == "fuchsia.hardware.platform.device.Service" {
                    (None, None)
                } else {
                    (Some(sop), None)
                }
            } else {
                (None, Some(Value::String(sop)))
            }
        } else {
            (None, None)
        };

        let mut primary_bind = BindPrimary {
            node: parent_name,
            compat: None,
            protocol,
            service,
            banjo: banjo_name,
            transport: Some(transport),
            pci: None,
            usb: None,
            acpi: None,
            sdio: None,
            id: None,
            nand: None,
            node_name: None,
            match_name: None,
            one_of: None,
            rules: None,
        };

        if let Some(b) = bind {
            if b.composite_name.is_some() {
                bind_config.composite_name = b.composite_name.clone();
            }
            primary_bind.compat = b.compat;
            primary_bind.pci = b.pci;
            primary_bind.usb = b.usb.clone();
            primary_bind.acpi = b.acpi;
            primary_bind.sdio = b.sdio;
            primary_bind.id = b.id;
            primary_bind.nand = b.nand;
            primary_bind.node_name = b.node_name.clone();
            primary_bind.match_name = b.match_name;
            primary_bind.one_of = b.one_of;
            primary_bind.rules = b.rules;
            if primary_bind.protocol.is_none() {
                primary_bind.protocol = b.protocol;
            }
            if primary_bind.protocol.is_none() {
                if let Some(bp) = b.usb.as_ref().and_then(|u| u.bind_protocol.as_ref()) {
                    primary_bind.protocol = Some(Value::String(bp.clone()));
                }
            }
            if primary_bind.service.is_none() {
                primary_bind.service = b.service;
            }
            if primary_bind.banjo.is_none() {
                primary_bind.banjo = b.banjo;
            }
        }

        bind_config.primary = Some(primary_bind);
    }

    let is_composite = bind_config.primary.is_some() || !additional_parents.is_empty();
    if is_composite && has_explicit_bind_block {
        return Err(anyhow::anyhow!(
            "Composite drivers cannot use 'program.requirements'. Move bind rules to the corresponding 'use' entry."
        ));
    }
    if !has_bind_rules {
        if is_composite {
            return Err(anyhow::anyhow!(
                "'program.bind: false' (no bind rules) cannot be combined with composite parent 'use' entries, which generate bind rules."
            ));
        }
        if args.bind_output.is_some() {
            return Err(anyhow::anyhow!(
                "'program.bind: false' declares a driver without bind rules, but a bind output was requested. Set 'disable_autobind = true' on the GN fuchsia_driver_dml target or 'disable_autobind = True' on the Bazel dml_outputs target."
            ));
        }
    }

    let final_use_entries = de_duplicate_use_entries(&cleaned_use_entries);

    // Generate CML if requested
    if let Some(cml_output) = &args.cml_output {
        let mut program_val = driver_dml.program.clone();
        if program_val.is_null() {
            program_val = Value::Object(serde_json::Map::new());
        }
        if let Some(obj) = program_val.as_object_mut() {
            obj.remove("requirements");
            obj.remove("bind");
            obj.remove("bind_rules");
            if !obj.contains_key("runner") {
                obj.insert("runner".to_string(), Value::String("driver".to_string()));
            }
            if !obj.contains_key("binary") && !obj.contains_key("compat") {
                obj.insert(
                    "binary".to_string(),
                    Value::String(format!("driver/{}.so", driver_name)),
                );
            }
            if has_bind_rules {
                obj.insert(
                    "bind".to_string(),
                    Value::String(format!("meta/bind/{}.bindbc", driver_name)),
                );
            }
        }

        let expose = driver_dml.expose.clone();
        let mut capabilities = driver_dml.capabilities.clone();

        // We need to clean up metadata capability from capabilities before writing to CML
        capabilities.retain(|cap| {
            if let Some(obj) = cap.as_object() { !obj.contains_key("driver_config") } else { true }
        });
        for cap in &mut capabilities {
            if let Some(obj) = cap.as_object_mut() {
                obj.remove("metadata");
                obj.remove("constraints");
                obj.remove("properties");
                obj.remove("defs");
                obj.remove("required");
            }
        }

        const COMPAT_SHARD: &str = "//sdk/lib/driver/compat/compat.shard.cml";
        let mut includes = Vec::new();
        if driver_dml.include_inspect {
            includes.push("inspect/client.shard.cml".to_string());
        }
        includes.push("syslog/client.shard.cml".to_string());
        let has_compat_program = program_val
            .as_object()
            .and_then(|o| o.get("compat"))
            .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()));
        if has_compat_program
            && !driver_dml
                .include
                .iter()
                .any(|inc| inc == COMPAT_SHARD || inc == COMPAT_SHARD.trim_start_matches("//"))
        {
            includes.push(COMPAT_SHARD.to_string());
        }
        includes.extend(driver_dml.include.clone());

        let mut cml = serde_json::json!({
            "include": includes,
            "program": program_val,
            "capabilities": capabilities,
            "use": final_use_entries,
            "expose": expose
        });
        if let Some(config) = &driver_dml.config {
            if let Some(cml_obj) = cml.as_object_mut() {
                cml_obj.insert("config".to_string(), config.clone());
            }
        }
        if let Some(facets) = &driver_dml.facets {
            if let Some(cml_obj) = cml.as_object_mut() {
                cml_obj.insert("facets".to_string(), facets.clone());
            }
        }

        let cml_code = serde_json::to_string_pretty(&cml)?;
        let json5_code = crate::cml_generator::json_to_json5(&cml_code);
        let header = format!(
            r#"// Copyright {year} The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// WARNING: THIS FILE IS GENERATED BY dmlc. DO NOT EDIT.

"#,
        );
        let final_cml_code = format!("{}{}", header, json5_code);
        std::fs::write(cml_output, final_cml_code).context("Failed to write CML file")?;
    }

    // Generate Bind if requested
    if let Some(bind_output) = &args.bind_output {
        let composite_name = driver_dml.composite_name.as_deref().unwrap_or(driver_name);
        let bind_code =
            generate_bind_file(composite_name, &bind_config, &additional_parents, year)?;
        std::fs::write(bind_output, bind_code).context("Failed to write bind file")?;
    }

    if let Some(depfile) = &args.depfile {
        let primary_output = args
            .h_output
            .as_deref()
            .or(args.cml_output.as_deref())
            .or(args.bind_output.as_deref())
            .or(args.cc_output.as_deref())
            .or(args.rs_output.as_deref())
            .ok_or_else(|| anyhow::anyhow!("--depfile requires at least one output path"))?;
        write_depfile(depfile, Path::new(primary_output), &included_deps)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_bind_rule_false() {
        let temp_dir = std::env::temp_dir().join("test_temp_generate_bind_rule_false");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "sample_driver",
            program: {
                bind: {
                    protocol: "fuchsia.acpi.BIND_PROTOCOL.DEVICE",
                },
            },
            use: [
                {
                    service: "fuchsia.boot.metadata.PartitionMap",
                    name: "partition_map",
                    generate_bind_rule: false,
                },
            ],
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let bind_path = temp_dir.join("sample.bind");
        let cml_path = temp_dir.join("sample.cml");

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: Some(cml_path.to_str().unwrap().to_string()),
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        assert!(!bind_content.contains("composite"));
        assert!(!bind_content.contains("partition_map"));
        assert!(
            bind_content.contains("fuchsia.BIND_PROTOCOL == fuchsia.acpi.BIND_PROTOCOL.DEVICE;")
        );

        let cml_content = std::fs::read_to_string(&cml_path).unwrap();
        assert!(cml_content.contains("fuchsia.boot.metadata.PartitionMap"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_generate_bind_rule_true_default() {
        let temp_dir = std::env::temp_dir().join("test_temp_generate_bind_rule_true");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "sample_composite",
            use: [
                {
                    service: "fuchsia.hardware.platform.device.Service",
                    name: "pdev",
                    primary: true,
                    bind: {
                        compat: "sample,hardware",
                    },
                },
                {
                    service: "fuchsia.hardware.gpio.Service",
                    name: "gpio-reset",
                },
            ],
        }"#;

        let dml_path = temp_dir.join("composite.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let bind_path = temp_dir.join("composite.bind");

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        assert!(bind_content.contains("composite sample_composite;"));
        assert!(bind_content.contains("primary parent \"pdev\""));
        assert!(bind_content.contains("parent \"gpio-reset\""));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_init_step_excluded_from_cml() {
        let temp_dir = std::env::temp_dir().join("test_temp_init_step_excluded");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "buttons_sample",
            use: [
                {
                    service: "fuchsia.hardware.platform.device.Service",
                    name: "pdev",
                    primary: true,
                    bind: {
                        compat: "sample,buttons",
                    },
                },
                {
                    service: "fuchsia.gpio.Init",
                    name: "gpio-init",
                    availability: "optional",
                },
                {
                    service: "fuchsia.hardware.gpio.Service",
                    name: "mic-mute",
                    availability: "optional",
                },
            ],
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let bind_path = temp_dir.join("sample.bind");
        let cml_path = temp_dir.join("sample.cml");

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: Some(cml_path.to_str().unwrap().to_string()),
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        assert!(bind_content.contains("optional parent \"gpio-init\""));
        assert!(bind_content.contains("fuchsia.Service == \"fuchsia.gpio.Init\";"));

        let cml_content = std::fs::read_to_string(&cml_path).unwrap();
        assert!(!cml_content.contains("fuchsia.gpio.Init"));
        assert!(cml_content.contains("fuchsia.hardware.gpio.Service"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_is_init_step_service() {
        assert!(is_init_step_service("fuchsia.gpio.Init"));
        assert!(is_init_step_service("fuchsia.clock.Init"));
        assert!(is_init_step_service("fuchsia.pwm.Init"));
        assert!(is_init_step_service("fuchsia.power.Init"));
        assert!(!is_init_step_service("fuchsia.hardware.gpio.Service"));
        assert!(!is_init_step_service("fuchsia.gpio"));
        assert!(!is_init_step_service("Init"));
        assert!(!is_init_step_service(".Init"));
        assert!(!is_init_step_service("fuchsia..Init"));
    }

    #[test]
    fn test_primary_use_entry_without_service_or_protocol() {
        let temp_dir = std::env::temp_dir().join("test_temp_primary_no_service");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "tas27xx_sample",
            use: [
                {
                    name: "tas27xx",
                    primary: true,
                    bind: {
                        compat: "ti,tas27xx",
                    },
                },
                {
                    service: "fuchsia.hardware.gpio.Service",
                    name: "gpio-reset",
                },
            ],
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let bind_path = temp_dir.join("sample.bind");
        let cml_path = temp_dir.join("sample.cml");

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: Some(cml_path.to_str().unwrap().to_string()),
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        assert!(bind_content.contains("primary parent \"tas27xx\""));
        assert!(bind_content.contains("fuchsia.COMPATIBLE == \"ti,tas27xx\";"));
        assert!(!bind_content.contains("fuchsia.BIND_PROTOCOL == ;"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_banjo_parent_capability() {
        let temp_dir = std::env::temp_dir().join("test_temp_banjo_capability");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "sample_driver",
            use: [
                {
                    banjo: "fuchsia.acpi.BIND_PROTOCOL.DEVICE",
                    name: "acpi",
                    primary: true,
                },
                {
                    banjo: "fuchsia.test.BIND_PROTOCOL.DEVICE",
                    name: "test",
                    availability: "optional",
                },
                {
                    service: "fuchsia.hardware.i2c.Service",
                    name: "i2c",
                },
            ],
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let bind_path = temp_dir.join("sample.bind");
        let cml_path = temp_dir.join("sample.cml");

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: Some(cml_path.to_str().unwrap().to_string()),
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        assert!(bind_content.contains(
            "primary parent \"acpi\" {\n  fuchsia.BIND_PROTOCOL == fuchsia.acpi.BIND_PROTOCOL.DEVICE;\n}"
        ));
        assert!(bind_content.contains(
            "optional parent \"test\" {\n  fuchsia.BIND_PROTOCOL == fuchsia.test.BIND_PROTOCOL.DEVICE;\n}"
        ));
        assert!(bind_content.contains(
            "parent \"i2c\" {\n  fuchsia.Service == \"fuchsia.hardware.i2c.Service\";\n}"
        ));

        let cml_content = std::fs::read_to_string(&cml_path).unwrap();
        assert!(!cml_content.contains("fuchsia.acpi.BIND_PROTOCOL"));
        assert!(!cml_content.contains("fuchsia.test.BIND_PROTOCOL"));
        assert!(!cml_content.contains("banjo"));
        assert!(cml_content.contains("fuchsia.hardware.i2c.Service"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_service_with_bind_protocol_errors() {
        let temp_dir = std::env::temp_dir().join("test_temp_service_bind_protocol_error");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "sample_driver_err",
            use: [
                {
                    service: "fuchsia.hardware.gpio.BIND_PROTOCOL.DEVICE",
                    name: "gpio",
                },
            ],
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: None,
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        let result = compile_driver(&args, "2026");
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("Use 'banjo: \"fuchsia.hardware.gpio.BIND_PROTOCOL.DEVICE\"' instead")
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_composite_name_override() {
        let temp_dir = std::env::temp_dir().join("test_temp_composite_name_override");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "aml_mipicsi",
            composite_name: "aml_mipi",
            use: [
                {
                    service: "fuchsia.hardware.platform.device.Service",
                    name: "pdev",
                    primary: true,
                    bind: {
                        compat: "amlogic,mipi-csi2",
                    },
                },
            ],
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let bind_path = temp_dir.join("sample.bind");
        let cml_path = temp_dir.join("sample.cml");

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: Some(cml_path.to_str().unwrap().to_string()),
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        assert!(bind_content.contains("composite aml_mipi;"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_string_bind_in_program_error() {
        let temp_dir = std::env::temp_dir().join("test_temp_string_bind_in_program_error");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "sample_driver",
            program: {
                runner: "driver",
                binary: "driver/sample.so",
                bind: "meta/bind/sample.bindbc"
            }
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: None,
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        let res = compile_driver(&args, "2026");
        assert!(res.is_err());
        assert!(
            res.unwrap_err().to_string().contains("DML does not support string 'program.bind'")
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_pci_primary() {
        let temp_dir = std::env::temp_dir().join("test_temp_compile_driver_pci_primary");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "sample_pci_driver",
            use: [
                {
                    service: "fuchsia.hardware.pci.Service",
                    name: "pci",
                    primary: true,
                    bind: {
                        pci: {
                            vid: "fuchsia.pci.VID.GOOGLE",
                            did: "0x0042",
                        },
                    },
                },
            ],
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let bind_path = temp_dir.join("sample.bind");
        let cml_path = temp_dir.join("sample.cml");

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: Some(cml_path.to_str().unwrap().to_string()),
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        assert!(bind_content.contains("primary parent \"pci\" {\n  fuchsia.Service == \"fuchsia.hardware.pci.Service\";\n  fuchsia.pci.VID == fuchsia.pci.VID.GOOGLE;\n  fuchsia.pci.DID == 0x0042;\n}"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_usb_non_composite() {
        let temp_dir = std::env::temp_dir().join("test_temp_compile_driver_usb_non_composite");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "sample_usb_driver",
            program: {
                bind: {
                    usb: {
                        vid: "0x1234",
                        pid: "0x5678",
                        bind_protocol: "fuchsia.usb.BIND_PROTOCOL.INTERFACE",
                    },
                },
            },
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let bind_path = temp_dir.join("sample.bind");

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        assert!(
            bind_content.contains("fuchsia.BIND_PROTOCOL == fuchsia.usb.BIND_PROTOCOL.INTERFACE;")
        );
        assert!(bind_content.contains("fuchsia.usb.VID == 0x1234;"));
        assert!(bind_content.contains("fuchsia.usb.PID == 0x5678;"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_legacy_pci_class_error() {
        let temp_dir = std::env::temp_dir().join("test_temp_compile_driver_legacy_pci_class_error");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        // 1. In use entry
        let dml_content_use = r#"{
            name: "sample_pci_driver",
            use: [
                {
                    service: "fuchsia.hardware.pci.Service",
                    name: "pci",
                    primary: true,
                    bind: {
                        pci_class: "0x01",
                    },
                },
            ],
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content_use).unwrap();

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: None,
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        let res = compile_driver(&args, "2026");
        assert!(res.is_err());
        let err = res.unwrap_err().to_string();
        assert!(
            err.contains("Legacy flat PCI field 'pci_class' is no longer supported. Use structured 'pci: { ... }' instead."),
            "Unexpected error: {err}"
        );

        // 2. In program.bind
        let dml_content_program = r#"{
            name: "sample_pci_driver",
            program: {
                bind: {
                    pci_subclass: "0x02",
                },
            },
        }"#;
        std::fs::write(&dml_path, dml_content_program).unwrap();

        let res = compile_driver(&args, "2026");
        assert!(res.is_err());
        let err = res.unwrap_err().to_string();
        assert!(
            err.contains("Legacy flat PCI field 'pci_subclass' is no longer supported. Use structured 'pci: { ... }' instead."),
            "Unexpected error: {err}"
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_match_name() {
        let temp_dir = std::env::temp_dir().join("test_temp_compile_driver_match_name");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "sample_match_name",
            use: [
                {
                    service: "fuchsia.hardware.gpio.Service",
                    name: "mic-mute",
                    bind: {
                        match_name: true,
                    },
                },
            ],
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let bind_path = temp_dir.join("sample.bind");

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        assert!(bind_content.contains("parent \"mic-mute\" {\n  fuchsia.Service == \"fuchsia.hardware.gpio.Service\";\n  fuchsia.NAME == \"mic-mute\";\n}"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_match_name_one_of() {
        let temp_dir = std::env::temp_dir().join("test_temp_compile_driver_match_name_one_of");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "sample_match_name_one_of",
            use: [
                {
                    service: "fuchsia.hardware.pwm.Service",
                    name: "pwm-big-cluster",
                    bind: {
                        one_of: [
                            { match_name: true },
                            {
                                rules: {
                                    "fuchsia.test.PWM_ID": "fuchsia.test.PWM_ID.AO_D",
                                },
                            },
                        ],
                    },
                },
            ],
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let bind_path = temp_dir.join("sample.bind");

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        assert!(bind_content.contains("if fuchsia.NAME == \"pwm-big-cluster\" {\n      true;\n  } else {\n      fuchsia.test.PWM_ID == fuchsia.test.PWM_ID.AO_D;\n  }"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_acpi_primary() {
        let temp_dir = std::env::temp_dir().join("test_temp_compile_driver_acpi_primary");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "sample_acpi_driver",
            use: [
                {
                    service: "fuchsia.hardware.acpi.Service",
                    name: "acpi",
                    primary: true,
                    bind: {
                        acpi: {
                            hid: "PNP0C0A",
                        },
                    },
                },
            ],
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let bind_path = temp_dir.join("sample.bind");

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        assert!(bind_content.contains("primary parent \"acpi\" {\n  fuchsia.Service == \"fuchsia.hardware.acpi.Service\";\n  fuchsia.acpi.HID == \"PNP0C0A\";\n}"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_cpp_parser_includes_generated_header_file_name() {
        let temp_dir = std::env::temp_dir().join("test_temp_cpp_parser_header_file_name");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        // The DML `name` differs from the name of the generated files.
        let dml_content = r#"{
            name: "sample_bind",
            capabilities: [
                {
                    service: "fuchsia.sample.Service",
                    metadata: {
                        id: "fuchsia.sample.Metadata",
                        schema: {
                            $schema: "http://json-schema.org/draft-07/schema#",
                            title: "SampleMetadata",
                            type: "object",
                            properties: {
                                value: { type: "integer", fuchsia_type: "uint32" },
                            },
                        },
                    },
                },
            ],
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let h_path = temp_dir.join("sample-driver_parser.h");
        let cc_path = temp_dir.join("sample-driver_parser.cc");

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: Some(h_path.to_str().unwrap().to_string()),
            cc_output: Some(cc_path.to_str().unwrap().to_string()),
            rs_output: None,
            cml_output: None,
            bind_output: None,
            namespace: Some("sample-driver_metadata".to_string()),
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let cc_content = std::fs::read_to_string(&cc_path).unwrap();
        assert!(cc_content.contains("#include \"sample-driver_parser.h\"\n"));
        assert!(!cc_content.contains("sample_bind_parser.h"));
        let h_content = std::fs::read_to_string(&h_path).unwrap();
        assert!(h_content.contains("struct SampleMetadata {"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_facets() {
        let temp_dir = std::env::temp_dir().join("test_temp_compile_driver_facets");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_with_facets = r#"{
            name: "sample_facets_driver",
            facets: {
                "fuchsia.dash.launcher-tool-urls": [
                    "fuchsia-pkg://fuchsia.com/sample-tool",
                ],
            },
        }"#;

        let dml_path = temp_dir.join("with_facets.dml");
        std::fs::write(&dml_path, dml_with_facets).unwrap();

        let cml_path = temp_dir.join("with_facets.cml");
        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: Some(cml_path.to_str().unwrap().to_string()),
            bind_output: None,
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let cml_content = std::fs::read_to_string(&cml_path).unwrap();
        let parsed_cml: Value = serde_json5::from_str(&cml_content).unwrap();
        assert_eq!(
            parsed_cml.get("facets"),
            Some(&serde_json::json!({
                "fuchsia.dash.launcher-tool-urls": [
                    "fuchsia-pkg://fuchsia.com/sample-tool"
                ]
            }))
        );

        let dml_without_facets = r#"{
            name: "plain_driver",
        }"#;

        let no_facets_dml_path = temp_dir.join("without_facets.dml");
        std::fs::write(&no_facets_dml_path, dml_without_facets).unwrap();

        let no_facets_cml_path = temp_dir.join("without_facets.cml");
        let no_facets_args = CompileDriverArgs {
            input_file: no_facets_dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: Some(no_facets_cml_path.to_str().unwrap().to_string()),
            bind_output: None,
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&no_facets_args, "2026").unwrap();

        let no_facets_cml_content = std::fs::read_to_string(&no_facets_cml_path).unwrap();
        let parsed_no_facets_cml: Value = serde_json5::from_str(&no_facets_cml_content).unwrap();
        assert!(parsed_no_facets_cml.get("facets").is_none());
        assert!(!no_facets_cml_content.contains("facets:"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    fn compile_to_cml(test_name: &str, dml_content: &str) -> Result<Value, anyhow::Error> {
        let temp_dir = std::env::temp_dir().join(test_name);
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();
        let cml_path = temp_dir.join("sample.cml");
        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: Some(cml_path.to_str().unwrap().to_string()),
            bind_output: None,
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };
        let result = compile_driver(&args, "2026")
            .map(|()| serde_json5::from_str(&std::fs::read_to_string(&cml_path).unwrap()).unwrap());
        let _ = std::fs::remove_dir_all(&temp_dir);
        result
    }

    #[test]
    fn test_compile_driver_include_inspect() {
        let default_cml =
            compile_to_cml("test_temp_include_inspect_default", r#"{ name: "sample" }"#).unwrap();
        assert_eq!(
            default_cml["include"],
            serde_json::json!(["inspect/client.shard.cml", "syslog/client.shard.cml"])
        );

        let no_inspect_cml = compile_to_cml(
            "test_temp_include_inspect_false",
            r#"{
                name: "sample",
                include_inspect: false,
                include: [ "driver_component/driver.shard.cml" ],
            }"#,
        )
        .unwrap();
        assert_eq!(
            no_inspect_cml["include"],
            serde_json::json!(["syslog/client.shard.cml", "driver_component/driver.shard.cml"])
        );
    }

    #[test]
    fn test_compile_driver_auto_include_compat_shard() {
        // When `program.compat` is set and compat shard is omitted, auto-include it right after
        // `syslog/client.shard.cml`.
        let compat_auto_cml = compile_to_cml(
            "test_temp_compat_shard_auto",
            r#"{
                name: "sample_compat",
                include: [ "driver_component/driver.shard.cml" ],
                program: {
                    compat: "driver/sample_compat.so",
                },
            }"#,
        )
        .unwrap();
        assert_eq!(
            compat_auto_cml["include"],
            serde_json::json!([
                "inspect/client.shard.cml",
                "syslog/client.shard.cml",
                "//sdk/lib/driver/compat/compat.shard.cml",
                "driver_component/driver.shard.cml",
            ])
        );

        // Deduplicate when `//sdk/lib/driver/compat/compat.shard.cml` is already listed,
        // preserving existing include ordering.
        let compat_dedup_cml = compile_to_cml(
            "test_temp_compat_shard_dedup",
            r#"{
                name: "sample_compat",
                include: [
                    "driver_component/driver.shard.cml",
                    "//sdk/lib/driver/compat/compat.shard.cml",
                ],
                program: {
                    compat: "driver/sample_compat.so",
                },
            }"#,
        )
        .unwrap();
        assert_eq!(
            compat_dedup_cml["include"],
            serde_json::json!([
                "inspect/client.shard.cml",
                "syslog/client.shard.cml",
                "driver_component/driver.shard.cml",
                "//sdk/lib/driver/compat/compat.shard.cml",
            ])
        );

        // Also deduplicate when listed without leading `//`.
        let compat_dedup_rel_cml = compile_to_cml(
            "test_temp_compat_shard_dedup_rel",
            r#"{
                name: "sample_compat",
                include: [ "sdk/lib/driver/compat/compat.shard.cml" ],
                program: {
                    compat: "driver/sample_compat.so",
                },
            }"#,
        )
        .unwrap();
        assert_eq!(
            compat_dedup_rel_cml["include"],
            serde_json::json!([
                "inspect/client.shard.cml",
                "syslog/client.shard.cml",
                "sdk/lib/driver/compat/compat.shard.cml",
            ])
        );

        // Non-compat drivers do NOT include `compat.shard.cml`.
        let non_compat_cml = compile_to_cml(
            "test_temp_non_compat_no_shard",
            r#"{
                name: "sample_dfv2",
                program: {
                    binary: "driver/sample_dfv2.so",
                },
            }"#,
        )
        .unwrap();
        assert_eq!(
            non_compat_cml["include"],
            serde_json::json!(["inspect/client.shard.cml", "syslog/client.shard.cml"])
        );

        // Non-string or empty `program.compat` values do NOT trigger auto-inclusion.
        for (test_name, dml_content) in [
            (
                "test_temp_compat_false_no_shard",
                r#"{
                    name: "sample_compat_false",
                    program: {
                        compat: false,
                    },
                }"#,
            ),
            (
                "test_temp_compat_empty_no_shard",
                r#"{
                    name: "sample_compat_empty",
                    program: {
                        compat: "",
                    },
                }"#,
            ),
        ] {
            let cml = compile_to_cml(test_name, dml_content).unwrap();
            assert_eq!(
                cml["include"],
                serde_json::json!(["inspect/client.shard.cml", "syslog/client.shard.cml"])
            );
        }
    }

    #[test]
    fn test_compile_driver_program_bind_false() {
        let cml = compile_to_cml(
            "test_temp_program_bind_false",
            r#"{
                name: "sample",
                program: { bind: false },
            }"#,
        )
        .unwrap();
        assert_eq!(
            cml["program"],
            serde_json::json!({ "runner": "driver", "binary": "driver/sample.so" })
        );

        // `requirements` is an alias of `bind`.
        let cml = compile_to_cml(
            "test_temp_program_requirements_false",
            r#"{
                name: "sample",
                program: { requirements: false },
            }"#,
        )
        .unwrap();
        assert!(cml["program"].get("bind").is_none());
    }

    #[test]
    fn test_compile_driver_program_bind_false_errors() {
        let temp_dir = std::env::temp_dir().join("test_temp_program_bind_false_errors");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let dml_path = temp_dir.join("sample.dml");
        let mut args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: Some(temp_dir.join("sample.bind").to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        // A bind output cannot be generated for a driver without bind rules.
        std::fs::write(&dml_path, r#"{ name: "sample", program: { bind: false } }"#).unwrap();
        let err = compile_driver(&args, "2026").unwrap_err().to_string();
        assert!(err.contains("Set 'disable_autobind = true'"), "Unexpected error: {err}");

        // Composite parents generate bind rules, so they conflict with `bind: false`.
        args.bind_output = None;
        std::fs::write(
            &dml_path,
            r#"{
                name: "sample",
                program: { bind: false },
                use: [ { service: "fuchsia.hardware.gpio.Service", name: "gpio" } ],
            }"#,
        )
        .unwrap();
        let err = compile_driver(&args, "2026").unwrap_err().to_string();
        assert!(
            err.contains("cannot be combined with composite parent"),
            "Unexpected error: {err}"
        );

        // Only `false` is accepted as a non-object bind value.
        std::fs::write(&dml_path, r#"{ name: "sample", program: { bind: true } }"#).unwrap();
        let err = compile_driver(&args, "2026").unwrap_err().to_string();
        assert!(err.contains("accepts a structured object, or `false`"), "Unexpected error: {err}");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_match_name_nested_one_of() {
        let temp_dir = std::env::temp_dir().join("test_temp_match_name_nested_one_of");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "sample_match_name_nested",
            use: [
                {
                    service: "fuchsia.hardware.gpio.Service",
                    name: "gpio-a",
                    bind: {
                        one_of: [
                            {
                                id: 1,
                                one_of: [ { nand: 2 }, { match_name: true } ],
                            },
                            { id: 3 },
                        ],
                    },
                },
            ],
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();
        let bind_path = temp_dir.join("sample.bind");
        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        assert!(
            bind_content.contains("        fuchsia.NAME == \"gpio-a\";\n"),
            "Unexpected bind:\n{bind_content}"
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_new_bind_shorthands_and_neq() {
        let temp_dir = std::env::temp_dir().join("test_temp_new_bind_shorthands_and_neq");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let dml_content = r#"{
            name: "sample_shorthands",
            use: [
                {
                    service: "fuchsia.hardware.sdio.DriverService",
                    name: "sdio-function-1",
                    primary: true,
                    bind: {
                        protocol: { neq: "fuchsia.usb.BIND_PROTOCOL.INTERFACE" },
                        sdio: {
                            vid: "0x02d0",
                            pid: "0x4345",
                            function: 1,
                        },
                        id: "fuchsia.test.ID.PRIMARY",
                        nand: "fuchsia.nand.CLASS.PARTMAP",
                    },
                },
            ],
        }"#;

        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();
        let bind_path = temp_dir.join("sample.bind");
        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();

        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        let expected = concat!(
            "primary parent \"sdio-function-1\" {\n",
            "  fuchsia.BIND_PROTOCOL != fuchsia.usb.BIND_PROTOCOL.INTERFACE;\n",
            "  fuchsia.Service == \"fuchsia.hardware.sdio.DriverService\";\n",
            "  fuchsia.sdio.VID == 0x02d0;\n",
            "  fuchsia.sdio.PID == 0x4345;\n",
            "  fuchsia.sdio.FUNCTION == 1;\n",
            "  fuchsia.ID == fuchsia.test.ID.PRIMARY;\n",
            "  fuchsia.nand.CLASS == fuchsia.nand.CLASS.PARTMAP;\n",
            "}\n",
        );
        assert!(bind_content.contains(expected), "Expected:\n{expected}\n\nGot:\n{bind_content}");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_rejects_unknown_bind_fields() {
        let temp_dir = std::env::temp_dir().join("test_temp_rejects_unknown_bind_fields");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let dml_path = temp_dir.join("sample.dml");
        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: None,
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        for bad_dml in [
            r#"{ name: "bad", program: { bind: { bogus: 1 } } }"#,
            r#"{ name: "bad", program: { bind: { pci: { bogus: 1 } } } }"#,
            r#"{ name: "bad", program: { bind: { sdio: { bogus: 1 } } } }"#,
            r#"{ name: "bad", use: [ { service: "fuchsia.sample.Service", name: "p", bind: { bogus: 1 } } ] }"#,
        ] {
            std::fs::write(&dml_path, bad_dml).unwrap();
            let err = compile_driver(&args, "2026").unwrap_err();
            let err_chain = format!("{err:#}");
            assert!(
                err_chain.contains("unknown field `bogus`"),
                "Expected unknown field error for {bad_dml}, got: {err_chain}"
            );
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_with_constants() {
        let temp_dir = std::env::temp_dir().join("test_temp_driver_with_constants");
        let _ = std::fs::remove_dir_all(&temp_dir);
        let root_dir = temp_dir.join("repo");
        let sdk_lib_dir = root_dir.join("sdk/lib");
        let driver_meta = root_dir.join("src/driver/meta");
        std::fs::create_dir_all(sdk_lib_dir.join("driver/dml")).unwrap();
        std::fs::create_dir_all(root_dir.join("shared")).unwrap();
        std::fs::create_dir_all(&driver_meta).unwrap();

        let sdk_pci_constants = sdk_lib_dir.join("driver/dml/pci.constants.dml");
        std::fs::write(
            &sdk_pci_constants,
            r#"{
                constants: {
                    pci: {
                        INTEL: 0x8086,
                        DEV_A: 0x1234,
                    },
                },
            }"#,
        )
        .unwrap();

        let rooted_usb_constants = root_dir.join("shared/usb.constants.dml");
        std::fs::write(
            &rooted_usb_constants,
            r#"{
                constants: {
                    usb: {
                        VENDOR: 0x18d1,
                        PRODUCT: 0x4ee1,
                    },
                },
            }"#,
        )
        .unwrap();

        let local_constants = driver_meta.join("local.constants.dml");
        std::fs::write(
            &local_constants,
            r#"{
                constants: {
                    pci: {
                        DEV_B: 0x5678,
                    },
                },
            }"#,
        )
        .unwrap();

        let dml_content = r#"{
            name: "sample_constants_driver",
            include: [
                "driver/dml/pci.constants.dml",
                "//shared/usb.constants.dml",
                "local.constants.dml",
                "driver_component/driver.shard.cml",
            ],
            constants: {
                LOCAL_SUBCLASS: 0x05,
                AUTOBIND: true,
                CUSTOM_TAG: "rev2",
                ALT_DID: 0x9abc,
            },
            program: {
                bind: {
                    rules: {
                        "fuchsia.BIND_AUTOBIND": "AUTOBIND",
                        "fuchsia.CUSTOM_TAG": "CUSTOM_TAG",
                        "fuchsia.ALT_DID": "ALT_DID",
                    },
                    one_of: [
                        {
                            pci: {
                                vid: "pci.INTEL",
                                did: ["pci.DEV_A", "pci.DEV_B"],
                                subclass: "LOCAL_SUBCLASS",
                            },
                        },
                        {
                            usb: {
                                vid: "usb.VENDOR",
                                pid: "usb.PRODUCT",
                            },
                        },
                    ],
                },
            },
        }"#;

        let dml_path = driver_meta.join("sample.dml");
        std::fs::write(&dml_path, dml_content).unwrap();

        let h_path = temp_dir.join("sample_parser.h");
        let bind_path = temp_dir.join("sample.bind");
        let cml_path = temp_dir.join("sample.cml");
        let depfile_path = temp_dir.join("sample.d");

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: Some(h_path.to_str().unwrap().to_string()),
            cc_output: None,
            rs_output: None,
            cml_output: Some(cml_path.to_str().unwrap().to_string()),
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: Some(root_dir),
            includepath: vec![sdk_lib_dir],
            depfile: Some(depfile_path.clone()),
        };

        compile_driver(&args, "2026").unwrap();

        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        let expected_rules = concat!(
            "fuchsia.ALT_DID == 39612;\n",
            "fuchsia.BIND_AUTOBIND == true;\n",
            "fuchsia.CUSTOM_TAG == \"rev2\";\n",
            "if fuchsia.pci.VID == 32902 {\n",
            "    accept fuchsia.pci.DID {\n",
            "      4660,\n",
            "      22136,\n",
            "    }\n",
            "    fuchsia.pci.SUBCLASS == 5;\n",
            "} else {\n",
            "    fuchsia.usb.VID == 6353;\n",
            "    fuchsia.usb.PID == 20193;\n",
            "}\n",
        );
        assert!(
            bind_content.contains(expected_rules),
            "Expected:\n{expected_rules}\n\nGot:\n{bind_content}"
        );

        let cml_content = std::fs::read_to_string(&cml_path).unwrap();
        assert!(!cml_content.contains("constants:"), "Unexpected constants in CML:\n{cml_content}");
        assert!(!cml_content.contains(".dml"), "Unexpected .dml include in CML:\n{cml_content}");
        assert!(
            cml_content.contains("driver_component/driver.shard.cml"),
            "Expected .cml shard preserved in CML:\n{cml_content}"
        );

        let depfile_content = std::fs::read_to_string(&depfile_path).unwrap();
        let expected_depfile = format!(
            "{}: {} {} {}\n",
            h_path.display(),
            sdk_pci_constants.display(),
            rooted_usb_constants.display(),
            local_constants.display(),
        );
        assert_eq!(depfile_content, expected_depfile);

        // --depfile without any output path returns an error.
        let no_output_args = CompileDriverArgs {
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: None,
            ..args
        };
        let err = compile_driver(&no_output_args, "2026").unwrap_err().to_string();
        assert!(err.contains("--depfile requires at least one output path"), "Got: {err}");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_rejects_unknown_top_level_fields() {
        let temp_dir = std::env::temp_dir().join("test_temp_rejects_unknown_top_level_fields");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let dml_path = temp_dir.join("sample.dml");
        std::fs::write(&dml_path, r#"{ name: "bad", composite: "foo" }"#).unwrap();

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: None,
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        let err = compile_driver(&args, "2026").unwrap_err();
        let err_chain = format!("{err:#}");
        assert!(
            err_chain.contains("unknown field `composite`"),
            "Expected unknown top-level field error, got: {err_chain}"
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_rejects_shorthand_rules() {
        let temp_dir = std::env::temp_dir().join("test_temp_rejects_shorthand_rules");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let dml_path = temp_dir.join("sample.dml");
        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: None,
            bind_output: None,
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        let cases = [
            (
                r#"{ name: "bad", program: { bind: { rules: { "fuchsia.pci.VID": "0x8086" } } } }"#,
                "pci: { vid: ... }",
            ),
            (
                r#"{ name: "bad", program: { bind: { one_of: [ { rules: { "fuchsia.usb.CLASS": "0x03" } } ] } } }"#,
                "usb: { class: ... }",
            ),
            (
                r#"{ name: "bad", use: [ { name: "p", primary: true, bind: { rules: { "fuchsia.NAME": "p" } } } ] }"#,
                "node_name: ... (or match_name: true)",
            ),
            (
                r#"{ name: "bad", use: [ { service: "fuchsia.hardware.gpio.Service", name: "g", bind: { rules: { "fuchsia.ID": 1 } } } ] }"#,
                "id: ...",
            ),
        ];

        for (bad_dml, expected_hint) in cases {
            std::fs::write(&dml_path, bad_dml).unwrap();
            let err = compile_driver(&args, "2026").unwrap_err().to_string();
            assert!(
                err.contains(expected_hint),
                "Expected '{expected_hint}' in error for {bad_dml}, got: {err}"
            );
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_match_name_shared_trigger_not_folded() {
        let temp_dir = std::env::temp_dir().join("test_temp_match_name_shared_trigger_not_folded");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let dml_path = temp_dir.join("sample.dml");
        let bind_path = temp_dir.join("sample.bind");
        let cml_path = temp_dir.join("sample.cml");

        // Arm 0's trigger is the shared `fuchsia.NAME == "adc-0"` (not the differing `fuchsia.ID`),
        // so folding must be skipped to preserve first-trigger-wins semantics.
        std::fs::write(
            &dml_path,
            r#"{
                name: "sample",
                composite_name: "sample",
                use: [
                    {
                        name: "pdev",
                        primary: true,
                        bind: { compat: "vendor,sample" },
                    },
                    {
                        name: "adc-0",
                        service: "fuchsia.hardware.adc.Service",
                        bind: {
                            one_of: [
                                { match_name: true, id: 0 },
                                { match_name: true, id: 1 },
                            ],
                        },
                    },
                ],
            }"#,
        )
        .unwrap();

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: Some(cml_path.to_str().unwrap().to_string()),
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        compile_driver(&args, "2026").unwrap();
        let bind_content = std::fs::read_to_string(&bind_path).unwrap();
        let expected = concat!(
            "parent \"adc-0\" {\n",
            "  fuchsia.Service == \"fuchsia.hardware.adc.Service\";\n",
            "  if fuchsia.NAME == \"adc-0\" {\n",
            "      fuchsia.ID == 0;\n",
            "  } else {\n",
            "      fuchsia.NAME == \"adc-0\";\n",
            "      fuchsia.ID == 1;\n",
            "  }\n",
            "}\n",
        );
        assert!(bind_content.contains(expected), "Expected:\n{expected}\n\nGot:\n{bind_content}");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_compile_driver_program_bind_unfilled_match_name_not_folded() {
        let temp_dir = std::env::temp_dir().join("test_temp_unfilled_match_name_not_folded");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();
        let dml_path = temp_dir.join("sample.dml");
        let bind_path = temp_dir.join("sample.bind");
        let cml_path = temp_dir.join("sample.cml");

        std::fs::write(
            &dml_path,
            r#"{
                name: "sample",
                program: {
                    bind: {
                        one_of: [
                            { match_name: true },
                            { match_name: true },
                        ],
                    },
                },
            }"#,
        )
        .unwrap();

        let args = CompileDriverArgs {
            input_file: dml_path.to_str().unwrap().to_string(),
            h_output: None,
            cc_output: None,
            rs_output: None,
            cml_output: Some(cml_path.to_str().unwrap().to_string()),
            bind_output: Some(bind_path.to_str().unwrap().to_string()),
            namespace: None,
            includeroot: None,
            includepath: vec![],
            depfile: None,
        };

        let err = compile_driver(&args, "2026").unwrap_err().to_string();
        assert!(err.contains("has no single-valued property"), "Unexpected error: {err}");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
