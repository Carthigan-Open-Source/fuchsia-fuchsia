// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use safe_string::TermSafe;
use std::convert::Infallible;
use zerocopy::{AlignmentError, ConvertError, SizeError};

#[derive(thiserror::Error, Debug)]
pub enum TraceError {
    #[error("Configuration error: {0}")]
    Config(#[from] ffx_config::ConfigError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Codec error: {0}")]
    Codec(#[from] fidl_codec_pure::Error),

    #[error("Failed to decode object info: {0}")]
    ObjectInfoDecode(
        #[from]
        ConvertError<
            AlignmentError<&'static [u8], zx_types::zx_info_handle_basic_t>,
            SizeError<&'static [u8], zx_types::zx_info_handle_basic_t>,
            Infallible,
        >,
    ),

    #[error(
        "Error: no category group found for {g}, you can add this category locally by calling \
              `ffx config set trace.category_groups.{g} '[\"list\", \"of\", \"categories\"]'`\
              or globally by adding it to data/config.json in the ffx trace plugin.",
        g = TermSafe::from_str_escaped(group)
    )]
    CategoryGroupNotFound { group: String },

    #[error("Error: category \"{}\" is invalid", TermSafe::from_str_escaped(name))]
    InvalidCategoryName { name: String },

    #[error(
        "Error: #{} contains an invalid category \"{}\"",
        TermSafe::from_str_escaped(group),
        TermSafe::from_str_escaped(category)
    )]
    InvalidCategoryInGroup { group: String, category: String },

    #[error("all_fidl_json.txt was not found in {path:?}")]
    AllFidlJsonNotFound { path: std::path::PathBuf },

    #[error("No build directory found.")]
    NoBuildDirectory,

    #[error("Format error: {0}")]
    Format(#[from] std::fmt::Error),

    #[error("Unknown method ordinal {ordinal}")]
    UnknownMethodOrdinal { ordinal: u64 },

    #[error(
        "Ambiguous request/response decoding:\nRequest: {}\nResponse: {}",
        TermSafe::from_str_escaped(request.to_string()),
        TermSafe::from_str_escaped(response.to_string())
    )]
    AmbiguousDecoding { request: fidl_codec_pure::Value, response: fidl_codec_pure::Value },
}

pub type Result<T> = std::result::Result<T, TraceError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn test_ambiguous_decoding_escapes_control_characters() {
        let err = TraceError::AmbiguousDecoding {
            request: fidl_codec_pure::Value::Object(vec![(
                "field".to_string(),
                fidl_codec_pure::Value::String("req\x1b[31m\nfake".to_string()),
            )]),
            response: fidl_codec_pure::Value::String("resp\u{009b}2J\x7f".to_string()),
        };
        assert_eq!(
            err.to_string(),
            "Ambiguous request/response decoding:\nRequest: { \"field\": \"req\\u{1b}[31m\\nfake\" }\nResponse: \"resp\\u{9b}2J\\u{7f}\""
        );

        assert_eq!(
            TraceError::InvalidCategoryName { name: "cat\x1b[31m\n".into() }.to_string(),
            "Error: category \"cat\\u{1b}[31m\\n\" is invalid"
        );
        assert_eq!(
            TraceError::InvalidCategoryInGroup {
                group: "grp\r".into(),
                category: "bad\u{009b}H".into(),
            }
            .to_string(),
            "Error: #grp\\r contains an invalid category \"bad\\u{9b}H\""
        );
        let missing_group =
            TraceError::CategoryGroupNotFound { group: "g\x1b[2J".into() }.to_string();
        assert!(!missing_group.contains('\x1b'));
        assert!(missing_group.contains("g\\u{1b}[2J"));
    }
}
