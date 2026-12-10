// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Result, anyhow};
use scrutiny_utils::zbi::*;
use serde_json::json;
use serde_json::value::Value;
use std::fs::File;
use std::io::prelude::*;
use std::path::PathBuf;

pub struct ZbiExtractCmdlineController {}

/// Extracts and concatenates all `ZBI_TYPE_CMDLINE` sections from a parsed ZBI,
/// matching Zircon's ZBI specification (`//sdk/lib/zbi-format/include/lib/zbi-format/zbi.h`)
/// and failing closed via `parse_zbi_cmdline_section` on any parser differential
/// between Zircon, `userboot`, and `component_manager`.
fn extract_cmdline_from_sections(zbi_sections: &[ZbiSection]) -> Result<String> {
    let mut found_cmdline = false;
    let mut cmdline_parts = Vec::new();
    for section in zbi_sections.iter() {
        if section.section_type == zbi::Type::CMDLINE {
            found_cmdline = true;
            let cmd_str = parse_zbi_cmdline_section(&section.buffer)?;
            if !cmd_str.is_empty() {
                cmdline_parts.push(cmd_str);
            }
        }
    }
    if !found_cmdline {
        return Err(anyhow!("Failed to find a cmdline section in the provided ZBI"));
    }
    Ok(cmdline_parts.join(" "))
}

impl ZbiExtractCmdlineController {
    pub fn extract(input: PathBuf) -> Result<Value> {
        let mut zbi_file = File::open(input)?;
        let mut zbi_buffer = Vec::new();
        zbi_file.read_to_end(&mut zbi_buffer)?;
        let mut reader = ZbiReader::new(zbi_buffer);
        let zbi_sections = reader.parse()?;
        Ok(json!(extract_cmdline_from_sections(&zbi_sections)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scrutiny_utils::zbi::test::zbi_with_sections_bytes;
    use tempfile::tempdir;

    fn write_zbi_and_extract(sections: &[(zbi::Type, &[u8])]) -> Result<Value> {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.zbi");
        std::fs::write(&path, zbi_with_sections_bytes(sections)).unwrap();
        ZbiExtractCmdlineController::extract(path)
    }

    #[test]
    fn test_extract_no_cmdline_section_fails() {
        assert!(write_zbi_and_extract(&[]).is_err());
        assert!(write_zbi_and_extract(&[(zbi::Type::DISCARD, b"ignored")]).is_err());
    }

    #[test]
    fn test_extract_nul_terminated_cmdline() {
        let val = write_zbi_and_extract(&[(zbi::Type::CMDLINE, b"a=1 b=2\0")]).unwrap();
        assert_eq!(val, json!("a=1 b=2"));
    }

    #[test]
    fn test_extract_non_nul_terminated_cmdline() {
        let val = write_zbi_and_extract(&[(zbi::Type::CMDLINE, b"kernel.panic=1")]).unwrap();
        assert_eq!(val, json!("kernel.panic=1"));
    }

    #[test]
    fn test_extract_empty_cmdline() {
        let val = write_zbi_and_extract(&[(zbi::Type::CMDLINE, b"")]).unwrap();
        assert_eq!(val, json!(""));
    }

    #[test]
    fn test_extract_single_and_multiple_trailing_nuls() {
        assert_eq!(write_zbi_and_extract(&[(zbi::Type::CMDLINE, b"\0")]).unwrap(), json!(""));
        assert_eq!(write_zbi_and_extract(&[(zbi::Type::CMDLINE, b"\0\0\0")]).unwrap(), json!(""));
        assert_eq!(
            write_zbi_and_extract(&[(zbi::Type::CMDLINE, b"a=1\0\0")]).unwrap(),
            json!("a=1")
        );
    }

    #[test]
    fn test_extract_rejects_leading_and_embedded_nuls() {
        assert!(write_zbi_and_extract(&[(zbi::Type::CMDLINE, b"\0a=1\0")]).is_err());
        assert!(write_zbi_and_extract(&[(zbi::Type::CMDLINE, b"a=1\0b=2\0")]).is_err());
        assert!(write_zbi_and_extract(&[(zbi::Type::CMDLINE, b"a=1\0\0b=2")]).is_err());
        assert!(
            write_zbi_and_extract(&[(
                zbi::Type::CMDLINE,
                b"console.shell=true \0console.shell=false\0",
            )])
            .is_err()
        );
    }

    #[test]
    fn test_extract_rejects_ambiguous_whitespace() {
        assert!(
            write_zbi_and_extract(&[(
                zbi::Type::CMDLINE,
                b"kernel.enable-debugging-syscalls=false\x0c",
            )])
            .is_err()
        );
        assert!(
            write_zbi_and_extract(&[(
                zbi::Type::CMDLINE,
                b"kernel.serial=none\x0cconsole.shell=true\0",
            )])
            .is_err()
        );
        assert!(write_zbi_and_extract(&[(zbi::Type::CMDLINE, b"a=1\x0bb=2")]).is_err());
        assert!(
            write_zbi_and_extract(&[(zbi::Type::CMDLINE, "a=1\u{00a0}b=2".as_bytes())]).is_err()
        );
    }

    #[test]
    fn test_extract_multiple_cmdline_sections() {
        assert_eq!(
            write_zbi_and_extract(&[(zbi::Type::CMDLINE, b"a=1"), (zbi::Type::CMDLINE, b"b=2"),])
                .unwrap(),
            json!("a=1 b=2")
        );
        assert_eq!(
            write_zbi_and_extract(&[(zbi::Type::CMDLINE, b""), (zbi::Type::CMDLINE, b"b=2\0"),])
                .unwrap(),
            json!("b=2")
        );
        assert_eq!(
            write_zbi_and_extract(&[
                (zbi::Type::CMDLINE, b"a=1\0"),
                (zbi::Type::DISCARD, b"ignored"),
                (zbi::Type::CMDLINE, b"b=2\0"),
            ])
            .unwrap(),
            json!("a=1 b=2")
        );
    }

    #[test]
    fn test_extract_invalid_utf8_fails() {
        assert!(write_zbi_and_extract(&[(zbi::Type::CMDLINE, &[0xff, 0xfe])]).is_err());
        assert!(
            write_zbi_and_extract(&[(zbi::Type::CMDLINE, b"a=1"), (zbi::Type::CMDLINE, &[0xff]),])
                .is_err()
        );
    }
}
