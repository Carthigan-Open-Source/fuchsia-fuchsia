// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Default and forward-compatible severity threshold helpers over generated
//! `fidl_fuchsia_logger::{Interest, Severity}`.
#![forbid(unsafe_code)]

use fidl_fuchsia_logger::{Interest, Severity};

/// Default minimum severity when `Interest.min_severity` is unset (`INFO`).
pub const DEFAULT_SEVERITY: Severity = Severity::INFO;

/// Forward-compatible flexible-enum normalization for
/// `fuchsia.diagnostics.types/Severity`: maps unknown intermediate or future
/// severity bytes up to the nearest canonical level (clamped at
/// [`Severity::FATAL`]) so unknown values never fail `LogSink.OnInit`.
#[curry::verified]
pub const fn normalize_severity(severity: Severity) -> Severity {
    let raw = severity.into_raw();
    if raw <= Severity::TRACE.into_raw() {
        Severity::TRACE
    } else if raw <= Severity::DEBUG.into_raw() {
        Severity::DEBUG
    } else if raw <= Severity::INFO.into_raw() {
        Severity::INFO
    } else if raw <= Severity::WARN.into_raw() {
        Severity::WARN
    } else if raw <= Severity::ERROR.into_raw() {
        Severity::ERROR
    } else {
        Severity::FATAL
    }
}

/// Effective normalized minimum severity for `interest`, defaulting to
/// [`DEFAULT_SEVERITY`] when `interest.min_severity` is `None`.
#[curry::verified]
pub const fn effective_min_severity(interest: Interest) -> Severity {
    match interest.min_severity {
        Some(s) => normalize_severity(s),
        None => DEFAULT_SEVERITY,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_severity_canonical_and_unknown() {
        assert!(normalize_severity(Severity::from_raw_allow_unknown(0)) == Severity::TRACE);
        assert!(normalize_severity(Severity::TRACE) == Severity::TRACE);
        assert!(normalize_severity(Severity::from_raw_allow_unknown(0x11)) == Severity::DEBUG);
        assert!(normalize_severity(Severity::DEBUG) == Severity::DEBUG);
        assert!(normalize_severity(Severity::from_raw_allow_unknown(0x21)) == Severity::INFO);
        assert!(normalize_severity(Severity::INFO) == Severity::INFO);
        assert!(normalize_severity(Severity::from_raw_allow_unknown(0x35)) == Severity::WARN);
        assert!(normalize_severity(Severity::WARN) == Severity::WARN);
        assert!(normalize_severity(Severity::from_raw_allow_unknown(0x41)) == Severity::ERROR);
        assert!(normalize_severity(Severity::ERROR) == Severity::ERROR);
        assert!(normalize_severity(Severity::FATAL) == Severity::FATAL);
        assert!(normalize_severity(Severity::from_raw_allow_unknown(0xFF)) == Severity::FATAL);
    }

    #[test]
    fn test_effective_min_severity_defaults_and_normalizes() {
        assert!(effective_min_severity(Interest::EMPTY) == DEFAULT_SEVERITY);
        assert!(
            effective_min_severity(Interest {
                min_severity: Some(Severity::from_raw_allow_unknown(0x35)),
            }) == Severity::WARN
        );
    }
}
